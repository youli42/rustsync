use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File},
    io,
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use cap_std::{ambient_authority, fs::Dir};
use iroh::SecretKey;
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use tempfile::NamedTempFile;

use crate::{FileStatus, IndexSnapshot, network::Peer, thumbnail};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct FileEntry {
    pub path: String,
    pub size: u64,
    pub hash: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preview_hash: Option<String>,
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
        validate_hash(&self.hash)?;
        if let Some(hash) = &self.preview_hash {
            validate_hash(hash)?;
        }
        ensure!(
            self.size <= i64::MAX as u64,
            "file size exceeds SQLite's integer range"
        );
        Ok(())
    }
}

pub(crate) fn validate_hash(hash: &str) -> Result<()> {
    let parsed = blake3::Hash::from_hex(hash).context("invalid content hash")?;
    ensure!(
        parsed.to_hex().as_str() == hash,
        "noncanonical content hash"
    );
    Ok(())
}

pub(crate) struct Share {
    root: Dir,
    state: PathBuf,
    preview_hashes: BTreeSet<String>,
    pub entries: BTreeMap<String, FileEntry>,
}

impl Share {
    pub fn scan(path: &Path, state: &Path) -> Result<Self> {
        let root = Dir::open_ambient_dir(path, ambient_authority())
            .with_context(|| format!("open shared directory {}", path.display()))?;
        let mut entries = BTreeMap::new();
        scan_dir(&root, "", &mut entries)?;
        let mut preview_hashes = BTreeSet::new();
        for entry in entries.values_mut() {
            if let Some(data) = thumbnail::generate(&root, entry) {
                let hash = blake3::hash(&data).to_hex().to_string();
                if preview_hashes.insert(hash.clone()) {
                    thumbnail::store(state, &hash, &data)?;
                }
                entry.preview_hash = Some(hash);
            }
        }
        Ok(Self {
            root,
            state: state.to_owned(),
            preview_hashes,
            entries,
        })
    }

    pub fn preview(&self, hash: &str) -> Result<Vec<u8>> {
        ensure!(
            self.preview_hashes.contains(hash),
            "thumbnail is not in the published index"
        );
        thumbnail::read(&self.state, hash)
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
                preview_hash: None,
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
            );
            CREATE TABLE IF NOT EXISTS file_previews (
                path TEXT PRIMARY KEY NOT NULL,
                hash TEXT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS released_files (
                path TEXT NOT NULL,
                hash TEXT NOT NULL,
                PRIMARY KEY (path, hash)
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
        let tx = self
            .0
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "INSERT OR REPLACE INTO source VALUES (1, ?1)",
            [peer.to_string()],
        )?;
        tx.execute("DELETE FROM files", [])?;
        tx.execute("DELETE FROM file_previews", [])?;
        {
            let mut insert = tx.prepare("INSERT INTO files VALUES (?1, ?2, ?3)")?;
            let mut insert_preview = tx.prepare("INSERT INTO file_previews VALUES (?1, ?2)")?;
            for entry in entries {
                entry.validate()?;
                insert.execute(params![entry.path, i64::try_from(entry.size)?, entry.hash])?;
                if let Some(hash) = &entry.preview_hash {
                    insert_preview.execute(params![entry.path, hash])?;
                }
            }
        }
        tx.execute(
            "DELETE FROM released_files WHERE NOT EXISTS (
                SELECT 1 FROM files
                WHERE files.path = released_files.path AND files.hash = released_files.hash
            )",
            [],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn index(&self, state: &Path) -> Result<Option<IndexSnapshot>> {
        let tx = self.0.unchecked_transaction()?;
        let peer = tx
            .query_row("SELECT peer FROM source", [], |row| row.get(0))
            .optional()?;
        let Some(peer) = peer else { return Ok(None) };
        let mut query = tx.prepare(
            "SELECT files.path, files.size, files.hash, file_previews.hash,
                    released_files.path IS NOT NULL
             FROM files LEFT JOIN file_previews ON file_previews.path = files.path
             LEFT JOIN released_files ON released_files.path = files.path AND released_files.hash = files.hash
             ORDER BY files.path",
        )?;
        let rows = query.query_map([], |row| Ok((read_entry(row)?, row.get::<_, bool>(4)?)))?;
        let mut files = Vec::new();
        for row in rows {
            let (entry, released) = row?;
            entry.validate()?;
            let cache = state.join("cache").join(entry.hash);
            let local = !released
                && fs::metadata(cache).is_ok_and(|info| info.is_file() && info.len() == entry.size);
            files.push(FileStatus {
                path: entry.path,
                size: entry.size,
                local,
                has_preview: entry.preview_hash.is_some(),
            });
        }
        drop(query);
        tx.commit()?;
        Ok(Some(IndexSnapshot { peer, files }))
    }

    pub fn lookup(&self, path: &str) -> Result<(Peer, FileEntry)> {
        lookup(&self.0, path)
    }

    pub fn materialize(
        &mut self,
        peer: Peer,
        entry: &FileEntry,
        state: &Path,
        downloaded: Option<NamedTempFile>,
    ) -> Result<Option<PathBuf>> {
        let tx = self
            .0
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let (current_peer, current) = lookup(&tx, &entry.path)?;
        ensure!(
            current_peer.id == peer.id && current.hash == entry.hash && current.size == entry.size,
            "file version changed during download; try get again"
        );
        let path = state.join("cache").join(&entry.hash);
        match downloaded {
            Some(temp) => {
                temp.persist(&path).context("publish verified cache file")?;
            }
            None if !body_is_valid(&path, entry)? => return Ok(None),
            None => {}
        }
        tx.execute(
            "DELETE FROM released_files WHERE path = ?1 AND hash = ?2",
            params![entry.path, entry.hash],
        )?;
        tx.commit()?;
        Ok(Some(path))
    }

    pub fn release(&mut self, path: &str, state: &Path) -> Result<u64> {
        let tx = self
            .0
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let (_, entry) = lookup(&tx, path)?;
        tx.execute(
            "INSERT OR IGNORE INTO released_files VALUES (?1, ?2)",
            params![entry.path, entry.hash],
        )?;
        let retained: bool = tx.query_row(
            "SELECT EXISTS (
                SELECT 1 FROM files WHERE files.hash = ?1 AND NOT EXISTS (
                    SELECT 1 FROM released_files WHERE released_files.path = files.path
                    AND released_files.hash = files.hash
                )
            )",
            [&entry.hash],
            |row| row.get(0),
        )?;
        let freed = if retained {
            0
        } else {
            match fs::remove_file(state.join("cache").join(&entry.hash)) {
                Ok(()) => entry.size,
                Err(error) if error.kind() == io::ErrorKind::NotFound => 0,
                Err(error) => return Err(error).context("remove local file cache"),
            }
        };
        tx.commit()?;
        Ok(freed)
    }
}

fn lookup(db: &Connection, path: &str) -> Result<(Peer, FileEntry)> {
    let path = path.replace('\\', "/");
    let (peer, entry) = db
        .query_row(
            "SELECT files.path, files.size, files.hash, file_previews.hash, source.peer
             FROM files CROSS JOIN source LEFT JOIN file_previews ON file_previews.path = files.path
             WHERE files.path = ?1",
            [&path],
            |row| Ok((row.get::<_, String>(4)?, read_entry(row)?)),
        )
        .optional()?
        .with_context(|| format!("file not found in the local index: {path:?}"))?;
    entry.validate()?;
    Ok((peer.parse()?, entry))
}

fn body_is_valid(path: &Path, entry: &FileEntry) -> Result<bool> {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error).context("open cached file"),
    };
    let metadata = file.metadata()?;
    if !metadata.is_file() || metadata.len() != entry.size {
        return Ok(false);
    }
    let mut hasher = blake3::Hasher::new();
    hasher.update_reader(file)?;
    Ok(hasher.finalize().to_hex().as_str() == entry.hash)
}

fn read_entry(row: &rusqlite::Row<'_>) -> rusqlite::Result<FileEntry> {
    let size: i64 = row.get(1)?;
    Ok(FileEntry {
        path: row.get(0)?,
        size: u64::try_from(size).map_err(|_| rusqlite::Error::IntegralValueOutOfRange(1, size))?,
        hash: row.get(2)?,
        preview_hash: row.get(3)?,
    })
}
