pub(crate) mod apply;
mod batch;
mod paths;
mod reclaim;
mod settings;
use settings::read_storage;
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File},
    io::{self, Seek, Write},
    path::{Path, PathBuf},
    sync::{Mutex, RwLock},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, ensure};
use cap_std::{ambient_authority, fs::Dir};
use iroh::{EndpointId, SecretKey};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use tempfile::NamedTempFile;

use crate::{
    FileStatus, IndexSnapshot, SyncMode,
    network::{Peer, StaleFile},
    peer::{self, Replica, Route, ShareId},
    share_code::ShareCodeKind,
    thumbnail,
};

/// 没有被当前索引引用的缓存副本只有在闲置一段时间后才回收，
/// 避免和正在读缩略图、写正文缓存的请求抢同一个文件。
const GARBAGE_GRACE: Duration = Duration::from_secs(10 * 60);

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct FileEntry {
    pub path: String,
    pub size: u64,
    pub hash: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preview_hash: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub times: Option<FileTimestamps>,
    /// Local hints only. Never sign or trust another device's scan stamp.
    #[serde(skip)]
    pub scan: Option<ScanStamp>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ScanStamp {
    modified: SystemTime,
    created: Option<SystemTime>,
    changed: i128,
}

// Restoring mtime after a same-length write still changes the OS status time.
// If it cannot be obtained, never reuse the previous content hash.
#[cfg(windows)]
fn change_time(dir: &Dir, name: &std::ffi::OsStr, _: &cap_std::fs::Metadata) -> Option<i128> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_BASIC_INFO, FileBasicInfo, GetFileInformationByHandleEx,
    };
    let file = dir.open(name).ok()?;
    let mut info = FILE_BASIC_INFO::default();
    // SAFETY: the handle lives through the call and the output buffer matches FileBasicInfo.
    let ok = unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle(),
            FileBasicInfo,
            (&raw mut info).cast(),
            size_of::<FILE_BASIC_INFO>() as u32,
        )
    };
    (ok != 0 && info.ChangeTime != 0).then_some(i128::from(info.ChangeTime))
}

#[cfg(unix)]
fn change_time(_: &Dir, _: &std::ffi::OsStr, meta: &cap_std::fs::Metadata) -> Option<i128> {
    use cap_std::fs::MetadataExt;
    let stamp = i128::from(meta.ctime()) * 1_000_000_000 + i128::from(meta.ctime_nsec());
    (stamp != 0).then_some(stamp)
}

#[cfg(not(any(unix, windows)))]
fn change_time(_: &Dir, _: &std::ffi::OsStr, _: &cap_std::fs::Metadata) -> Option<i128> {
    None
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct FileTimestamps {
    pub modified: Option<FileTimestamp>,
    pub created: Option<FileTimestamp>,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub(crate) struct FileTimestamp {
    pub seconds: u64,
    pub nanos: u32,
}

impl FileTimestamp {
    pub(crate) fn from_system(time: SystemTime) -> Option<Self> {
        let duration = time.duration_since(UNIX_EPOCH).ok()?;
        Some(Self {
            seconds: duration.as_secs(),
            nanos: duration.subsec_nanos(),
        })
    }

    pub fn system_time(self) -> Option<SystemTime> {
        if self.nanos >= 1_000_000_000 {
            return None;
        }
        UNIX_EPOCH.checked_add(Duration::new(self.seconds, self.nanos))
    }

    pub fn unix_millis(self) -> Option<u64> {
        self.seconds
            .checked_mul(1000)?
            .checked_add(u64::from(self.nanos / 1_000_000))
    }
}

impl FileEntry {
    pub fn validate(&self) -> Result<()> {
        validate_path(&self.path)?;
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

pub(crate) fn validate_path(path: &str) -> Result<()> {
    ensure!(
        path.split('/').all(|part| {
            !matches!(part, "" | "." | "..")
                && !part.eq_ignore_ascii_case(".RustSync")
                && !part.ends_with(['.', ' '])
                && !part.contains(['\\', ':'])
                && !part.chars().any(char::is_control)
        }),
        "invalid relative file path: {:?}",
        path
    );
    Ok(())
}

pub(crate) fn validate_hash(hash: &str) -> Result<()> {
    let parsed = blake3::Hash::from_hex(hash).context("invalid content hash")?;
    ensure!(
        parsed.to_hex().as_str() == hash,
        "noncanonical content hash"
    );
    Ok(())
}

/// A rejected merge can be retried after the local owner has journaled a
/// real rename. Never rewrite a peer's signed path or invent an index alias.
#[derive(Debug)]
pub(crate) struct CaseConflicts(pub Vec<[String; 2]>);

impl std::fmt::Display for CaseConflicts {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let [a, b] = &self.0[0];
        write!(f, "「{a}」与「{b}」仅大小写不同，无法同时写入，请先改名")
    }
}

impl std::error::Error for CaseConflicts {}

// Use the same portable namespace for every member, including implicit
// parent directories. Otherwise a Linux author can create an unusable Windows tree.
fn check_namespace<'a>(
    files: impl Iterator<Item = &'a str>,
    directories: impl Iterator<Item = &'a str>,
) -> Result<()> {
    let mut names = BTreeMap::new();
    let mut conflicts = Vec::new();
    for (path, directory) in directories
        .map(|p| (p, true))
        .chain(files.map(|p| (p, false)))
    {
        let parents = path.match_indices('/').map(|(i, _)| (&path[..i], true));
        for (part, dir) in parents.chain(std::iter::once((path, directory))) {
            if let Some((old, was_dir)) = names.insert(part.to_lowercase(), (part, dir)) {
                if !dir && !was_dir && old != part {
                    conflicts.push([old.to_owned(), part.to_owned()]);
                } else {
                    ensure!(
                        dir && was_dir && old == part,
                        "「{old}」与「{part}」路径冲突，已取消合并"
                    );
                }
            }
        }
    }
    if !conflicts.is_empty() {
        for source in conflicts.iter().flatten() {
            let target = crate::rename::case_destination(source);
            ensure!(
                !names.contains_key(&target.to_lowercase()),
                "冲突副本「{target}」已存在，请手动改名"
            );
        }
        return Err(CaseConflicts(conflicts).into());
    }
    Ok(())
}

pub(crate) struct Share {
    root: Dir,
    state: PathBuf,
    /// 索引快照：刷新时整块替换，读请求只在取条目时短暂持锁。
    index: RwLock<IndexState>,
    /// 上次刷新完成时间，用来合并同时到达的索引请求。
    refreshed_at: Mutex<Option<Instant>>,
}

struct IndexState {
    quality: crate::IndexQuality,
    entries: BTreeMap<String, FileEntry>,
    preview_hashes: BTreeSet<String>,
}

impl Share {
    pub fn scan(path: &Path, state: &Path) -> Result<Self> {
        let root = Dir::open_ambient_dir(path, ambient_authority())
            .with_context(|| format!("open shared directory {}", path.display()))?;
        let share = Self {
            root,
            state: state.to_owned(),
            index: RwLock::new(IndexState {
                quality: Default::default(),
                entries: BTreeMap::new(),
                preview_hashes: BTreeSet::new(),
            }),
            refreshed_at: Mutex::new(None),
        };
        share.refresh_since(Instant::now())?;
        Ok(share)
    }

    pub fn snapshot(&self) -> Vec<FileEntry> {
        self.read_index().entries.values().cloned().collect()
    }

    pub fn entry(&self, path: &str, hash: &str) -> Option<FileEntry> {
        self.read_index()
            .entries
            .get(path)
            .filter(|entry| entry.hash == hash)
            .cloned()
    }

    /// 扫描一次共享目录并替换索引快照；在 requested_at 之前已经完成的刷新会被复用。
    /// 扫描失败时保留上一版索引，避免发布端整体失效。
    pub fn refresh_since(&self, requested_at: Instant) -> Result<bool> {
        self.refresh(requested_at, false)
    }

    pub fn refresh(&self, requested_at: Instant, force: bool) -> Result<bool> {
        let mut refreshed = self
            .refreshed_at
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if !force && refreshed.is_some_and(|at| at >= requested_at) {
            return Ok(false);
        }
        let _scan = crate::index_task::Task::new(&self.state, "扫描文件目录", 0);
        let previous = self.read_index().entries.clone();
        let preview_directory = thumbnail::share_directory(&self.state);
        let mut entries = scan_tree(&self.root, Some(&previous), force)?;
        let desktop = self
            .state
            .file_name()
            .is_some_and(|name| name == ".RustSync");
        let options = if desktop {
            let catalog = Catalog::open(&self.state)?;
            for (path, (entry, _)) in catalog.evicted()? {
                entries.entry(path).or_insert(entry);
            }
            catalog.storage_config()?.options
        } else {
            crate::StorageOptions {
                thumbnails: true,
                ..Default::default()
            }
        };
        crate::blocks::capture_tree(&self.state, &self.root, &entries, options)?;
        let quality_changed = self.read_index().quality != options.quality;
        let mut preview_hashes = BTreeSet::new();
        for entry in entries.values_mut() {
            if !options.thumbnails
                || (quality_changed && self.root.symlink_metadata(&entry.path).is_ok())
            {
                entry.preview_hash = None;
                continue;
            }
            if force
                && let Some(old) = previous.get(&entry.path)
                && old.hash == entry.hash
            {
                entry.preview_hash = old.preview_hash.clone();
            }
            if entry
                .preview_hash
                .as_ref()
                .is_some_and(|hash| !preview_directory.join(format!("{hash}.jpg")).is_file())
            {
                entry.preview_hash = None;
            }
            if !desktop
                && entry.preview_hash.is_none()
                && let Some(data) = thumbnail::generate(&self.root, entry, options.quality)
            {
                let hash = blake3::hash(&data).to_hex().to_string();
                if preview_hashes.insert(hash.clone()) {
                    thumbnail::store_in(&preview_directory, &hash, &data)?;
                }
                entry.preview_hash = Some(hash);
            }
            if let Some(hash) = &entry.preview_hash {
                preview_hashes.insert(hash.clone());
            }
        }
        let live = preview_hashes.clone();
        {
            let mut index = self
                .index
                .write()
                .unwrap_or_else(|error| error.into_inner());
            index.quality = options.quality;
            index.entries = entries;
            index.preview_hashes = preview_hashes;
        }
        *refreshed = Some(Instant::now());
        sweep_hashed(&preview_directory, &live, Some(".jpg"));
        Ok(true)
    }

    /// Decode off the scan lock. The directory remains readable and new revisions
    /// can be signed while a large photo collection is being processed.
    pub fn generate_images(&self, files: Vec<FileEntry>) -> Result<()> {
        let catalog = Catalog::open(&self.state)?;
        let options = catalog.storage_config()?.options;
        if !options.thumbnails && !options.metadata {
            return Ok(());
        }
        let mut pending = Vec::new();
        for file in files {
            if thumbnail::supported(&file.path)
                && self.root.symlink_metadata(&file.path).is_ok()
                && ((options.thumbnails && file.preview_hash.is_none())
                    || (options.metadata && catalog.dimensions(&file.hash)?.is_none()))
            {
                pending.push(file);
            }
        }
        if pending.is_empty() {
            return Ok(());
        }
        let progress = crate::index_task::Task::new(&self.state, "生成图片索引", pending.len());
        let directory = thumbnail::share_directory(&self.state);
        for file in pending {
            let current = catalog.storage_config()?.options;
            if current.quality != options.quality || (!current.thumbnails && !current.metadata) {
                break;
            }
            if current.metadata {
                catalog.index_image(&self.root, &file)?;
            }
            if current.thumbnails
                && file.preview_hash.is_none()
                && let Some(data) = thumbnail::generate(&self.root, &file, current.quality)
            {
                let hash = blake3::hash(&data).to_hex().to_string();
                let latest = catalog.storage_config()?.options;
                if !latest.thumbnails || latest.quality != current.quality {
                    break;
                }
                thumbnail::store_in(&directory, &hash, &data)?;
                let _scan = self.refreshed_at.lock().unwrap_or_else(|e| e.into_inner());
                let mut index = self.index.write().unwrap_or_else(|e| e.into_inner());
                if index.quality == current.quality
                    && let Some(entry) = index.entries.get_mut(&file.path)
                    && entry.hash == file.hash
                {
                    entry.preview_hash = Some(hash.clone());
                    index.preview_hashes.insert(hash);
                }
            }
            progress.advance(1);
        }
        Ok(())
    }

    pub fn preview(&self, hash: &str) -> Result<Vec<u8>> {
        ensure!(
            self.read_index().preview_hashes.contains(hash),
            "thumbnail is not in the published index"
        );
        thumbnail::read_in(&thumbnail::share_directory(&self.state), hash)
    }

    pub fn open(&self, entry: &FileEntry) -> Result<File> {
        let file = match self.root.open(&entry.path) {
            Ok(file) => file,
            Err(error) => {
                if matches!(
                    error.kind(),
                    io::ErrorKind::NotFound
                        | io::ErrorKind::NotADirectory
                        | io::ErrorKind::IsADirectory
                ) || self
                    .root
                    .metadata(&entry.path)
                    .is_ok_and(|metadata| !metadata.is_file())
                {
                    return Err(StaleFile.into());
                }
                return Err(error).context("open indexed file");
            }
        };
        let metadata = file.metadata()?;
        if !metadata.is_file() || metadata.len() != entry.size {
            return Err(StaleFile.into());
        }
        Ok(file.into_std())
    }

    fn read_index(&self) -> std::sync::RwLockReadGuard<'_, IndexState> {
        self.index.read().unwrap_or_else(|error| error.into_inner())
    }
}

/// A partial Cloud Files placeholder has a logical length but is not a
/// local file body. Opening it for hashing would call back into our provider.
pub(crate) fn needs_recall(meta: &cap_std::fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use cap_std::fs::MetadataExt;
        use windows_sys::Win32::Storage::FileSystem::*;
        let bits = meta.file_attributes();
        bits & FILE_ATTRIBUTE_REPARSE_POINT != 0
            && bits
                & (FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS
                    | FILE_ATTRIBUTE_RECALL_ON_OPEN
                    | FILE_ATTRIBUTE_OFFLINE)
                != 0
    }
    #[cfg(not(windows))]
    {
        let _ = meta;
        false
    }
}

pub(crate) fn scan_tree(
    root: &Dir,
    previous: Option<&BTreeMap<String, FileEntry>>,
    force: bool,
) -> Result<BTreeMap<String, FileEntry>> {
    Ok(scan_working_tree(root, previous, force)?.0)
}

pub(crate) fn scan_working_tree(
    root: &Dir,
    previous: Option<&BTreeMap<String, FileEntry>>,
    force: bool,
) -> Result<(BTreeMap<String, FileEntry>, bool)> {
    let mut entries = BTreeMap::new();
    let mut complete = true;
    scan_dir(root, "", &mut entries, previous, force, &mut complete)?;
    Ok((entries, complete))
}

fn scan_dir(
    dir: &Dir,
    prefix: &str,
    entries: &mut BTreeMap<String, FileEntry>,
    previous: Option<&BTreeMap<String, FileEntry>>,
    force: bool,
    complete: &mut bool,
) -> Result<()> {
    for child in dir.entries()? {
        let child = child?;
        let filename = child.file_name();
        let Some(name) = filename.to_str() else {
            *complete = false;
            eprintln!("skip non-UTF-8 file name under {prefix:?}");
            continue;
        };
        if name
            .trim_end_matches(['.', ' '])
            .eq_ignore_ascii_case(".RustSync")
        {
            continue;
        }
        let path = format!("{prefix}{name}");
        let Ok(kind) = child.file_type() else {
            *complete = false;
            keep_previous(entries, previous, &path, false);
            continue;
        };
        if kind.is_dir() {
            match dir.open_dir(&filename) {
                Ok(child) => scan_dir(
                    &child,
                    &format!("{path}/"),
                    entries,
                    previous,
                    force,
                    complete,
                )?,
                Err(error) => {
                    *complete = false;
                    eprintln!("keep {path:?}: {error}");
                    keep_previous(entries, previous, &format!("{path}/"), true);
                }
            }
        } else if kind.is_file() {
            let Ok(metadata) = child.metadata() else {
                *complete = false;
                keep_previous(entries, previous, &path, false);
                continue;
            };
            if needs_recall(&metadata) {
                continue;
            }
            let mtime = metadata.modified().ok().map(|time| time.into_std());
            let created = metadata.created().ok().map(|time| time.into_std());
            let scan = mtime.and_then(|modified| {
                Some(ScanStamp {
                    modified,
                    created,
                    changed: change_time(dir, &filename, &metadata)?,
                })
            });
            let reused = previous
                .and_then(|previous| previous.get(&path))
                .filter(|old| {
                    !force && scan.is_some() && old.scan == scan && old.size == metadata.len()
                });
            let entry = match reused {
                Some(old) => old.clone(),
                None => {
                    let Ok(mut file) = dir.open(&filename) else {
                        *complete = false;
                        keep_previous(entries, previous, &path, false);
                        continue;
                    };
                    let mut hasher = blake3::Hasher::new();
                    let Ok(size) = io::copy(&mut file, &mut hasher)
                        .with_context(|| format!("hash shared file {path:?}"))
                    else {
                        *complete = false;
                        keep_previous(entries, previous, &path, false);
                        continue;
                    };
                    let modified = mtime.and_then(FileTimestamp::from_system);
                    let created_at = created.and_then(FileTimestamp::from_system);
                    let times =
                        (modified.is_some() || created_at.is_some()).then_some(FileTimestamps {
                            modified,
                            created: created_at,
                        });
                    let entry = FileEntry {
                        path: path.clone(),
                        size,
                        hash: hasher.finalize().to_hex().to_string(),
                        preview_hash: None,
                        times,
                        scan,
                    };
                    entry.validate()?;
                    entry
                }
            };
            entries.insert(path, entry);
        }
    }
    Ok(())
}

/// 读不了的文件保留上一版索引项，避免一次临时 IO 失败让远端以为文件被删。
fn keep_previous(
    entries: &mut BTreeMap<String, FileEntry>,
    previous: Option<&BTreeMap<String, FileEntry>>,
    path: &str,
    prefix_match: bool,
) {
    let Some(previous) = previous else { return };
    for (candidate, entry) in previous {
        let matches = if prefix_match {
            candidate.starts_with(path)
        } else {
            candidate == path
        };
        if matches {
            entries.insert(candidate.clone(), entry.clone());
        }
    }
}

pub(crate) struct Catalog(Connection, PathBuf);

pub(crate) enum IndexWrite<'a> {
    Update(Option<&'a [String]>),
    Rename(&'a crate::rename::Pending),
    Observed(&'a BTreeMap<String, String>),
}

#[cfg(not(target_os = "android"))]
pub(crate) type CatalogLock = File;
#[cfg(target_os = "android")]
pub(crate) type CatalogLock = tokio::sync::OwnedMutexGuard<()>;

// Rust's File::lock is unsupported on Android, and emulated shared storage
// can reject flock even when the app has full storage access. All sync jobs
// in the Android app run in one process. Keep the desktop lock granularity.
#[cfg(any(target_os = "android", test))]
mod process_locks {
    use std::{
        collections::BTreeMap,
        path::{Path, PathBuf},
        sync::{Arc, Mutex, Weak},
    };
    use tokio::sync::Mutex as JobMutex;

    pub(super) fn for_path(path: &Path) -> Arc<JobMutex<()>> {
        static LOCKS: Mutex<BTreeMap<PathBuf, Weak<JobMutex<()>>>> = Mutex::new(BTreeMap::new());
        let mut locks = LOCKS.lock().unwrap();
        if let Some(lock) = locks.get(path).and_then(Weak::upgrade) {
            return lock;
        }
        locks.retain(|_, lock| lock.strong_count() > 0);
        let lock = Arc::new(JobMutex::new(()));
        locks.insert(path.to_owned(), Arc::downgrade(&lock));
        lock
    }

    #[test]
    fn same_key_serializes_while_other_folders_and_jobs_stay_independent() {
        let path = Path::new("a/sync.lock");
        let held = for_path(path).blocking_lock_owned();
        let waiter = for_path(path);
        assert!(waiter.try_lock().is_err());
        assert!(for_path(Path::new("a/replication.lock")).try_lock().is_ok());
        assert!(for_path(Path::new("b/sync.lock")).try_lock().is_ok());
        drop(held);
        let resumed = waiter.try_lock_owned().unwrap();
        assert!(for_path(path).try_lock().is_err());
        drop(resumed);
        assert!(for_path(path).try_lock().is_ok());
    }
}

pub(crate) type Copies = BTreeMap<String, BTreeMap<String, String>>;

#[derive(Default)]
pub(crate) struct Reports {
    pub copies: Copies,
    pub times: BTreeMap<String, u64>,
}

impl Catalog {
    pub fn lock_replication(state: &Path) -> Result<CatalogLock> {
        Self::lock_file(state, "replication.lock")
    }

    // A simultaneous attempt to release both copies must fail, not deadlock.
    pub fn try_lock_replication(state: &Path) -> Result<CatalogLock> {
        Self::try_lock_file(state, "replication.lock")
    }

    fn try_lock_file(state: &Path, name: &str) -> Result<CatalogLock> {
        #[cfg(target_os = "android")]
        {
            let key = state.canonicalize()?.join(name);
            Ok(process_locks::for_path(&key).try_lock_owned()?)
        }
        #[cfg(not(target_os = "android"))]
        {
            let file = fs::OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .open(state.join(name))?;
            file.try_lock()?;
            Ok(file)
        }
    }

    pub fn lock_sync(state: &Path) -> Result<CatalogLock> {
        Self::lock_file(state, "sync.lock")
    }

    pub fn lock_origin(state: &Path, share: ShareId) -> Result<CatalogLock> {
        Self::lock_file(
            state,
            &format!("origin-{}.lock", blake3::Hash::from_bytes(share).to_hex()),
        )
    }

    #[cfg(target_os = "android")]
    fn lock_file(state: &Path, name: &str) -> Result<CatalogLock> {
        // All callers acquire the lock in spawn_blocking. Release the map
        // mutex before waiting, and keep the owned guard across async work.
        let key = state.canonicalize()?.join(name);
        Ok(process_locks::for_path(&key).blocking_lock_owned())
    }

    #[cfg(not(target_os = "android"))]
    fn lock_file(state: &Path, name: &str) -> Result<CatalogLock> {
        let file = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(state.join(name))
            .with_context(|| format!("open {name}"))?;
        file.lock().with_context(|| format!("lock {name}"))?;
        Ok(file)
    }

    pub(crate) fn read_only(state: &Path) -> Result<Self> {
        let db = Connection::open_with_flags(
            state.join("index.sqlite3"),
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )?;
        Ok(Self(db, state.to_owned()))
    }

    pub fn open(state: &Path) -> Result<Self> {
        let mut db = Connection::open(state.join("index.sqlite3"))?;
        db.busy_timeout(Duration::from_secs(5))?;
        db.execute_batch(
            "CREATE TABLE IF NOT EXISTS device (
                singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
                key BLOB NOT NULL CHECK (length(key) = 32)
            );
            CREATE TABLE IF NOT EXISTS packed_replacements(
                path TEXT PRIMARY KEY, old_hash TEXT NOT NULL, identity BLOB NOT NULL);
            CREATE TABLE IF NOT EXISTS member_events (
                path TEXT PRIMARY KEY NOT NULL, kind INTEGER NOT NULL,
                event BLOB NOT NULL, seen BLOB
            ) WITHOUT ROWID;
            CREATE INDEX IF NOT EXISTS member_directories ON member_events(path) WHERE kind=2;
            CREATE TABLE IF NOT EXISTS member_view (
                id INTEGER PRIMARY KEY CHECK (id=1), payload TEXT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS image_metadata (
                hash TEXT PRIMARY KEY,
                width INTEGER NOT NULL,
                height INTEGER NOT NULL
            );
            CREATE TABLE IF NOT EXISTS storage_settings (
                id INTEGER PRIMARY KEY CHECK (id = 1),
                payload TEXT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS device_inventory (
                share TEXT NOT NULL,
                device TEXT NOT NULL,
                files TEXT NOT NULL,
                PRIMARY KEY (share, device)
            );
            CREATE TABLE IF NOT EXISTS inventory_times (
                share TEXT NOT NULL,
                device TEXT NOT NULL,
                reported_ms INTEGER NOT NULL,
                PRIMARY KEY (share, device)
            );
            CREATE TABLE IF NOT EXISTS pending_unholds (
                path TEXT NOT NULL,
                hash TEXT NOT NULL,
                holder TEXT NOT NULL,
                payload TEXT NOT NULL,
                PRIMARY KEY (path, hash, holder)
            );
            CREATE TABLE IF NOT EXISTS origin_evicted (
                path TEXT PRIMARY KEY,
                payload TEXT NOT NULL,
                holder TEXT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS replica_holds (
                hash TEXT NOT NULL,
                path TEXT NOT NULL,
                PRIMARY KEY (hash, path)
            );
            CREATE TABLE IF NOT EXISTS sync_preferences (
                id INTEGER PRIMARY KEY CHECK (id = 1),
                mode TEXT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS folder_preferences (
                id INTEGER PRIMARY KEY CHECK (id = 1),
                backup_deleted INTEGER NOT NULL
            );
            CREATE TABLE IF NOT EXISTS pending_rename (
                id INTEGER PRIMARY KEY CHECK (id=1),
                payload TEXT NOT NULL,
                published INTEGER NOT NULL CHECK (published IN (0,1))
            );
            CREATE TABLE IF NOT EXISTS materialized_files (
                path TEXT PRIMARY KEY,
                hash TEXT NOT NULL
            );
            CREATE INDEX IF NOT EXISTS materialized_hash ON materialized_files(hash);
            CREATE TABLE IF NOT EXISTS working_copy (
                id INTEGER PRIMARY KEY CHECK (id=1),
                payload TEXT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS explorer_bases (
                path TEXT PRIMARY KEY,
                hash TEXT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS file_times (
                path TEXT PRIMARY KEY,
                payload TEXT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS publisher_name (
                peer TEXT PRIMARY KEY,
                name TEXT NOT NULL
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
            CREATE TABLE IF NOT EXISTS replica (
                singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
                payload TEXT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS origin_revisions (
                share BLOB PRIMARY KEY NOT NULL,
                digest BLOB NOT NULL,
                revision INTEGER NOT NULL
            );
            CREATE TABLE IF NOT EXISTS forgotten_peers (
                share TEXT NOT NULL,
                device TEXT NOT NULL,
                PRIMARY KEY (share, device)
            );
            CREATE TABLE IF NOT EXISTS peer_routes (
                share BLOB NOT NULL,
                member TEXT NOT NULL,
                issued INTEGER NOT NULL,
                payload TEXT NOT NULL,
                PRIMARY KEY (share, member)
            );
            CREATE TABLE IF NOT EXISTS delta_bases (
                path TEXT PRIMARY KEY NOT NULL,
                hash TEXT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS released_files (
                path TEXT NOT NULL,
                hash TEXT NOT NULL,
                PRIMARY KEY (path, hash)
            );
            CREATE TABLE IF NOT EXISTS predefined_hosts (
                scope TEXT NOT NULL,
                folder BLOB NOT NULL,
                hosts TEXT NOT NULL,
                PRIMARY KEY (scope, folder)
            );
            CREATE TABLE IF NOT EXISTS share_codes (
                folder BLOB NOT NULL,
                token BLOB NOT NULL CHECK (length(token) = 32),
                expires_at INTEGER,
                used_by TEXT,
                PRIMARY KEY (folder, token)
            );
            CREATE INDEX IF NOT EXISTS by_body ON files(hash);
            CREATE INDEX IF NOT EXISTS by_preview ON file_previews(hash);
            CREATE INDEX IF NOT EXISTS by_delta ON delta_bases(hash);
            CREATE UNIQUE INDEX IF NOT EXISTS permanent_share_code ON share_codes(folder)
                WHERE expires_at IS NULL;
            CREATE TABLE IF NOT EXISTS share_members (
                folder BLOB NOT NULL,
                device TEXT NOT NULL,
                PRIMARY KEY (folder, device)
            );",
        )?;
        settings::migrate(&mut db)?;
        paths::migrate(&mut db)?;
        apply::init(&db)?;
        Ok(Self(db, state.to_owned()))
    }

    /// 设备身份单独存文件（Windows 由目录 ACL、Unix 由 0600 保护），
    /// 旧版本存在数据库里的密钥会在首次使用时迁移出来。
    pub fn identity(&self) -> Result<SecretKey> {
        let path = self.1.join("identity.key");
        if let Some(identity) = read_identity(&path)? {
            self.wipe_legacy_identity()?;
            return Ok(identity);
        }
        let legacy = self.legacy_identity()?;
        let bytes = legacy.unwrap_or_else(|| SecretKey::generate().to_bytes());
        let identity = match persist_identity(&path, &bytes) {
            Ok(()) => SecretKey::from_bytes(&bytes),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                read_identity(&path)?.context("device identity vanished while adopting it")?
            }
            Err(error) => return Err(error).context("write device identity"),
        };
        self.wipe_legacy_identity()?;
        Ok(identity)
    }

    // Repository admission keys live alongside the device identity, never in
    // the synchronized directory, its public index or a reusable invitation.
    pub fn repository_key(&self, peer: Peer, install: Option<&SecretKey>) -> Result<SecretKey> {
        ensure!(peer.is_repository(), "expected a peer repository");
        let path = self.1.join(format!("{}.key", peer));
        if let Some(key) = install {
            ensure!(key.public() == peer.id, "repository key mismatch");
            match persist_identity(&path, &key.to_bytes()) {
                Ok(()) => return Ok(key.clone()),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => (),
                Err(e) => return Err(e.into()),
            }
        }
        let key = read_identity(&path)?.context("missing repository key")?;
        ensure!(key.public() == peer.id, "repository key mismatch");
        Ok(key)
    }

    /// 旧版本把私钥存在数据库里；删除行时压紧页面，尽量避免密钥字节留在库文件中。
    fn wipe_legacy_identity(&self) -> Result<()> {
        let present: bool =
            self.0
                .query_row("SELECT EXISTS (SELECT 1 FROM device)", [], |row| row.get(0))?;
        if !present {
            return Ok(());
        }
        self.0
            .execute_batch("PRAGMA secure_delete = ON; DELETE FROM device; VACUUM;")?;
        Ok(())
    }

    fn legacy_identity(&self) -> Result<Option<[u8; 32]>> {
        let stored: Option<Vec<u8>> = self
            .0
            .query_row("SELECT key FROM device", [], |row| row.get(0))
            .optional()?;
        match stored {
            Some(bytes) => {
                ensure!(bytes.len() == 32, "stored device key is damaged");
                Ok(Some(bytes.try_into().expect("length checked")))
            }
            None => Ok(None),
        }
    }

    pub fn member_view(&self) -> Result<crate::changes::View> {
        Self::read_view(&self.0)
    }

    pub(crate) fn read_view(db: &Connection) -> Result<crate::changes::View> {
        paths::read(db)
    }

    pub fn save_index(
        &mut self,
        peer: Peer,
        entries: &[FileEntry],
        predefined_hosts: Option<&[String]>,
        replica: Option<&Replica>,
        changes: Vec<crate::changes::Change>,
        offline: bool,
    ) -> Result<Vec<FileEntry>> {
        self.write_index(
            peer,
            entries,
            IndexWrite::Update(predefined_hosts),
            replica,
            changes,
            offline,
        )
    }

    pub fn write_index(
        &mut self,
        peer: Peer,
        entries: &[FileEntry],
        operation: IndexWrite<'_>,
        replica: Option<&Replica>,
        changes: Vec<crate::changes::Change>,
        offline: bool,
    ) -> Result<Vec<FileEntry>> {
        let tx = self
            .0
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let repository = peer.is_repository();
        if repository {
            ensure!(
                entries.is_empty()
                    && replica
                        .is_some_and(|r| r.stamp.is_none() && Some(r.ticket.share) == peer.share),
                "unexpected repository base"
            );
        }
        let peer = peer.to_string();
        let same_source: bool = tx.query_row(
            "SELECT EXISTS (SELECT 1 FROM source WHERE peer = ?1)",
            [&peer],
            |row| row.get(0),
        )?;
        let previous = read_replica(&tx)?;
        let same_scope = match (previous.as_ref(), replica) {
            (Some(previous), Some(next)) => previous.ticket.share == next.ticket.share,
            (None, None) => same_source,
            _ => false,
        };
        if let Some(replica) = replica {
            if !repository
                && same_scope
                && let Some(previous) = previous
            {
                let current = replica.legacy_stamp()?;
                let prior = previous.legacy_stamp()?;
                ensure!(
                    current.revision > prior.revision
                        || (current.revision == prior.revision && current.digest == prior.digest),
                    "received an older or conflicting signed index"
                );
            }
            tx.execute(
                "INSERT OR REPLACE INTO replica VALUES (1, ?1)",
                [serde_json::to_string(replica)?],
            )?;
        } else {
            tx.execute("DELETE FROM replica", [])?;
        }
        let affected = (repository && same_scope && paths::normalized(&tx)?).then(|| {
            changes
                .iter()
                .map(|change| change.path.clone())
                .collect::<BTreeSet<_>>()
        });
        // Ordinary RS3 updates are path-local. Journaled moves additionally
        // verify the resulting tree and therefore need the complete view.
        let partial = affected
            .as_ref()
            .filter(|_| matches!(operation, IndexWrite::Update(_)));
        let mut view = if let Some(paths) = partial {
            paths::load(&tx, Some(paths))?
        } else if same_scope {
            Self::read_view(&tx)?
        } else {
            Default::default()
        };
        view.offline = !repository && offline;
        apply::record(
            &tx,
            repository && same_scope && matches!(operation, IndexWrite::Update(_)),
            &changes,
        )?;
        // The tombstone may have been superseded while this peer was offline.
        // Record the boundary with the signed merge, even for an index-only refresh.
        let mut prior = BTreeMap::new();
        if repository
            && same_scope
            && !changes.is_empty()
            && read_config(&tx)?.kind == Some(crate::StorageKind::Blocks)
        {
            for change in &changes {
                if let Some(old) = view.pending.get(&change.path) {
                    // A previous index-only refresh may already have received
                    // a tombstone, while the working head still exists.
                    prior.insert(change.path.clone(), old.identity());
                }
            }
        }
        let (mut merged, conflicts) =
            view.merge(entries, replica.map_or(0, Replica::revision), changes);
        for (path, old) in prior {
            if let Some(new) = view
                .pending
                .get(&path)
                .filter(|c| c.file.is_some() && c.identity() != old)
            {
                tx.execute(
                    "INSERT INTO packed_replacements(path,old_hash,identity)
                     SELECT path,hash,?2 FROM materialized_files WHERE path=?1
                     ON CONFLICT(path) DO UPDATE SET identity=excluded.identity",
                    params![path, new.identity().as_slice()],
                )?;
            }
        }
        if repository {
            paths::store(&tx, &view, affected.as_ref())?;
        } else {
            if !same_scope {
                tx.execute("DELETE FROM member_events", [])?;
            }
            tx.execute(
                "INSERT OR REPLACE INTO member_view VALUES (1,?1)",
                [serde_json::to_string(&view)?],
            )?;
        }
        let entries = merged.as_slice();
        if same_scope {
            let mut previous = tx.prepare(
                "SELECT hash, size FROM files WHERE path = ?1 AND hash <> ?2
                 AND NOT EXISTS (SELECT 1 FROM released_files
                    WHERE released_files.path = files.path AND released_files.hash = files.hash)",
            )?;
            let mut save = tx.prepare("INSERT OR REPLACE INTO delta_bases VALUES (?1, ?2)")?;
            for entry in entries {
                if affected
                    .as_ref()
                    .is_some_and(|paths| !paths.contains(&entry.path))
                {
                    continue;
                }
                let basis = previous
                    .query_row(params![entry.path, entry.hash], |row| {
                        Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)? as u64))
                    })
                    .optional()?;
                if let Some((hash, size)) = basis
                    && size >= crate::delta::MIN_FILE_SIZE
                    && validate_hash(&hash).is_ok()
                    && fs::metadata(self.1.join("cache").join(&hash))
                        .is_ok_and(|meta| meta.is_file() && meta.len() == size)
                {
                    save.execute(params![entry.path, hash])?;
                }
            }
        } else {
            tx.execute("DELETE FROM delta_bases", [])?;
            tx.execute("DELETE FROM released_files", [])?;
        }
        tx.execute("INSERT OR REPLACE INTO source VALUES (1, ?1)", [&peer])?;
        match operation {
            IndexWrite::Update(Some(hosts)) => {
                write_predefined_hosts(&tx, "received", peer.as_bytes(), hosts)?
            }
            IndexWrite::Update(None) => {}
            IndexWrite::Observed(moves) => {
                let original = read_storage(&tx)?;
                let mut storage = original.clone();
                let mut files = Vec::new();
                for (to, from) in moves {
                    ensure!(
                        view.pending
                            .get(from)
                            .is_some_and(|e| !e.directory && e.file.is_none()),
                        "原路径有并发更改"
                    );
                    let edit = view.pending.get(to).context("改名目标未发布")?;
                    ensure!(edit.directory || edit.file.is_some(), "目标路径有并发更改");
                    if edit.file.is_some() {
                        tx.execute("DELETE FROM materialized_files WHERE path=?1", [from])?;
                        tx.execute("DELETE FROM explorer_bases WHERE path=?1", [from])?;
                        tx.execute(
                            "UPDATE OR IGNORE replica_holds SET path=?1 WHERE path=?2",
                            params![to, from],
                        )?;
                        files.push((from.clone(), to.clone()));
                    }
                    if let Some(value) = storage.policies.remove(from) {
                        storage.policies.insert(to.clone(), value);
                    }
                    if let Some(value) = storage.accessed.remove(from) {
                        storage.accessed.insert(to.clone(), value);
                    }
                }
                settings::write(&tx, &original, &storage)?;
                if let Some(plan) = crate::rename::Pending::published_files(files.into_iter()) {
                    tx.execute(
                        "INSERT INTO pending_rename VALUES(1,?1,1)",
                        [serde_json::to_string(&plan)?],
                    )?;
                }
            }
            IndexWrite::Rename(plan) => {
                let trees = view.trees();
                for item in plan.items() {
                    item.verify_result(entries, &trees)?;
                }
                ensure!(tx.execute("UPDATE pending_rename SET published=1 WHERE id=1 AND published=0 AND payload=?1",
                    [serde_json::to_string(plan)?])? == 1, "改名记录已改变");
                for item in plan.items() {
                    Self::move_materialized(
                        &tx,
                        &item.source,
                        &item.destination,
                        item.projected.then_some(&trees),
                    )?;
                }
            }
        }
        paths::write_files(&tx, entries, affected.as_ref())?;
        if partial.is_some() {
            merged = paths::files(&tx)?;
            let dirs = tx
                .prepare("SELECT path FROM member_events WHERE kind=2")?
                .query_map([], |r| r.get(0))?
                .collect::<rusqlite::Result<Vec<String>>>()?;
            check_namespace(
                merged.iter().map(|f| f.path.as_str()),
                dirs.iter().map(String::as_str),
            )?;
        } else {
            check_namespace(
                merged.iter().map(|file| file.path.as_str()),
                view.pending
                    .values()
                    .filter(|change| change.directory)
                    .map(|change| change.path.as_str()),
            )?;
        }
        for file in conflicts {
            if let Some(mut source) = local_body(&self.1, &file, read_config(&tx)?.kind)? {
                let directory = self.1.parent().context("missing local root")?;
                ensure!(
                    self.1.file_name().is_some_and(|n| n == ".RustSync"),
                    "not a folder replica"
                );
                let root = Dir::open_ambient_dir(directory, ambient_authority())?;
                let (mut copy, slot) =
                    crate::folder::temporary_slot(&root, directory, "conflicts")?;
                io::copy(&mut source, copy.as_file_mut())?;
                copy.as_file().sync_all()?;
                let folder = slot.with_extension("conflict");
                root.create_dir(&folder)?;
                let name = Path::new(&file.path)
                    .file_name()
                    .context("invalid filename")?;
                root.rename(slot, &root, folder.join(name))?;
            }
        }

        tx.execute(
            "DELETE FROM delta_bases WHERE NOT EXISTS (
                SELECT 1 FROM files WHERE files.path = delta_bases.path AND files.hash <> delta_bases.hash
            )",
            [],
        )?;
        tx.execute(
            "DELETE FROM released_files WHERE NOT EXISTS (
                SELECT 1 FROM files
                WHERE files.path = released_files.path AND files.hash = released_files.hash
            )",
            [],
        )?;
        tx.commit()?;
        self.recover_staged();
        Ok(merged)
    }

    pub fn index(&self, state: &Path) -> Result<Option<IndexSnapshot>> {
        let tx = self.0.unchecked_transaction()?;
        let peer = tx
            .query_row("SELECT peer FROM source", [], |row| row.get::<_, String>(0))
            .optional()?;
        let Some(peer) = peer else { return Ok(None) };
        let mut query = tx.prepare(
            "SELECT files.path, files.size, files.hash, file_previews.hash, file_times.payload,
                    released_files.path IS NOT NULL
             FROM files LEFT JOIN file_previews ON file_previews.path = files.path
             LEFT JOIN file_times ON file_times.path = files.path
             LEFT JOIN released_files ON released_files.path = files.path AND released_files.hash = files.hash
             ORDER BY files.path",
        )?;
        let rows = query.query_map([], |row| Ok((read_entry(row)?, row.get::<_, bool>(5)?)))?;
        let mut files = Vec::new();
        for row in rows {
            let (entry, released) = row?;
            entry.validate()?;
            let cache = state.join("cache").join(&entry.hash);
            let local = !released
                && fs::metadata(cache).is_ok_and(|info| info.is_file() && info.len() == entry.size);
            files.push(FileStatus {
                path: entry.path,
                content_hash: entry.hash,
                size: entry.size,
                modified_ms: entry
                    .times
                    .as_ref()
                    .and_then(|times| times.modified?.unix_millis()),
                created_ms: entry
                    .times
                    .as_ref()
                    .and_then(|times| times.created?.unix_millis()),
                local,
                dimensions: None,
                pinned: false,
                expires_ms: None,
                holders: Vec::new(),
                has_preview: entry.preview_hash.as_ref().is_some_and(|hash| {
                    thumbnail::path(state, hash).is_ok_and(|path| path.is_file())
                }),
            });
        }
        drop(query);
        let predefined_hosts = read_predefined_hosts(&tx, "received", peer.as_bytes())?;
        let mut peers = Vec::new();
        let mut names = BTreeMap::new();
        let replica = read_replica(&tx)?;
        let share_id = replica
            .as_ref()
            .map(|replica| crate::presence::share_label(replica.ticket.share));
        if let Some(replica) = replica {
            let origin: Peer = peer.parse()?;
            names = member_names(&tx, origin.id, replica.ticket.share)?;
            for route in read_routes(&tx, replica.ticket.share)? {
                if route.ticket.member != replica.ticket.member
                    && route.ticket.member != origin.id
                    && route.verify(origin.id, replica.ticket.share).is_ok()
                {
                    peers.push(route.ticket.member.to_string());
                }
            }
        }
        let forgotten = if let Some(label) = &share_id {
            forgotten_peers(&tx, label)?
        } else {
            BTreeSet::new()
        };
        let view = Self::read_view(&tx)?;
        let directory_versions = view.trees();
        let delete_revision = view.delete_revision();
        check_namespace(
            files.iter().map(|file| file.path.as_str()),
            directory_versions.keys().map(String::as_str),
        )?;
        tx.commit()?;
        Ok(Some(IndexSnapshot {
            peer: peer.clone(),
            files,
            directories: directory_versions.keys().cloned().collect(),
            directory_versions,
            delete_revision,
            predefined_hosts,
            peers,
            forgotten,
            member_names: names,
            inventory_times: BTreeMap::new(),
            share_id,
            publisher_name: self
                .0
                .query_row(
                    "SELECT name FROM publisher_name WHERE peer = ?1",
                    [&peer],
                    |row| row.get(0),
                )
                .optional()?,
        }))
    }

    pub fn set_publisher_name(&self, peer: Peer, name: &str) -> Result<()> {
        self.0.execute(
            "INSERT OR REPLACE INTO publisher_name VALUES (?1, ?2)",
            params![peer.to_string(), name],
        )?;
        Ok(())
    }

    pub fn predefined_hosts(&self, scope: &str, folder: &[u8]) -> Result<Vec<String>> {
        read_predefined_hosts(&self.0, scope, folder)
    }

    pub fn set_predefined_hosts(&self, scope: &str, folder: &[u8], hosts: &[String]) -> Result<()> {
        write_predefined_hosts(&self.0, scope, folder, hosts)
    }

    pub fn share_code(&mut self, folder: &[u8], kind: ShareCodeKind) -> Result<[u8; 32]> {
        let token = SecretKey::generate().to_bytes();
        let tx = self
            .0
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let token = match kind {
            ShareCodeKind::Permanent => {
                tx.execute(
                    "INSERT INTO share_codes (folder, token) VALUES (?1, ?2) ON CONFLICT DO NOTHING",
                    params![folder, token.as_slice()],
                )?;
                let existing: Vec<u8> = tx.query_row(
                    "SELECT token FROM share_codes WHERE folder = ?1 AND expires_at IS NULL",
                    [folder],
                    |row| row.get(0),
                )?;
                existing
                    .try_into()
                    .map_err(|_| anyhow::anyhow!("stored share code is damaged"))?
            }
            ShareCodeKind::Temporary => {
                tx.execute(
                    "DELETE FROM share_codes WHERE folder = ?1 AND expires_at <= unixepoch()",
                    [folder],
                )?;
                tx.execute(
                    "INSERT INTO share_codes (folder, token, expires_at) VALUES (?1, ?2, unixepoch() + 900)",
                    params![folder, token.as_slice()],
                )?;
                token
            }
        };
        tx.commit()?;
        Ok(token)
    }

    pub fn authorize_share_code(
        &mut self,
        folder: &[u8],
        token: &[u8; 32],
        device: &str,
    ) -> Result<bool> {
        let tx = self
            .0
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let allowed: bool = tx.query_row(
            "SELECT EXISTS (
                SELECT 1 FROM share_codes WHERE folder = ?1 AND token = ?2
                    AND (expires_at IS NULL OR expires_at > unixepoch())
                    AND (used_by IS NULL OR used_by = ?3)
            )",
            params![folder, token.as_slice(), device],
            |row| row.get(0),
        )?;
        if allowed {
            tx.execute(
                "INSERT OR IGNORE INTO share_members VALUES (?1, ?2)",
                params![folder, device],
            )?;
            tx.execute(
                "UPDATE share_codes SET used_by = ?3 WHERE folder = ?1 AND token = ?2 AND expires_at IS NOT NULL",
                params![folder, token.as_slice(), device],
            )?;
        }
        tx.commit()?;
        Ok(allowed)
    }

    pub fn admit_member(&self, folder: &[u8], device: &str) -> Result<()> {
        self.0.execute(
            "INSERT OR IGNORE INTO share_members VALUES (?1, ?2)",
            params![folder, device],
        )?;
        Ok(())
    }

    pub fn share_member(&self, folder: &[u8], device: &str) -> Result<bool> {
        Ok(self.0.query_row(
            "SELECT EXISTS (SELECT 1 FROM share_members WHERE folder = ?1 AND device = ?2)",
            params![folder, device],
            |row| row.get(0),
        )?)
    }

    pub fn share_members(&self, folder: &[u8]) -> Result<Vec<String>> {
        let mut query = self
            .0
            .prepare("SELECT device FROM share_members WHERE folder = ?1 ORDER BY device")?;
        Ok(query
            .query_map([folder], |row| row.get(0))?
            .collect::<rusqlite::Result<_>>()?)
    }

    /// Check a whole selection against one consistent snapshot without hydration.
    pub(crate) fn verify_files<'a>(
        &self,
        files: impl IntoIterator<Item = (&'a str, &'a str)>,
    ) -> Result<()> {
        let snapshot = self.0.unchecked_transaction()?;
        let mut lookup = snapshot.prepare("SELECT hash FROM files WHERE path = ?1")?;
        for (path, expected) in files {
            validate_path(path)?;
            let hash: String = lookup.query_row([path], |row| row.get(0))?;
            ensure!(hash == expected, "file revision changed");
        }
        Ok(())
    }

    pub fn lookup(&self, path: &str) -> Result<(Peer, FileEntry)> {
        lookup(&self.0, path)
    }

    pub fn replica(&self, origin: Peer) -> Result<Option<Replica>> {
        let tx = self.0.unchecked_transaction()?;
        let source = tx
            .query_row("SELECT peer FROM source", [], |row| row.get::<_, String>(0))
            .optional()?;
        if source.as_deref() == Some(origin.to_string().as_str()) {
            read_replica(&tx)
        } else {
            Ok(None)
        }
    }

    pub fn replica_owner(&self) -> Result<Option<(Peer, Replica)>> {
        let tx = self.0.unchecked_transaction()?;
        read_replica_owner(&tx)
    }

    pub fn replica_index(&self, share: ShareId) -> Result<(Replica, Vec<FileEntry>)> {
        self.read_directory(share, false)
    }
    pub fn signed_base(&self, share: ShareId) -> Result<(Replica, Vec<FileEntry>)> {
        self.read_directory(share, true)
    }
    fn read_directory(&self, share: ShareId, original: bool) -> Result<(Replica, Vec<FileEntry>)> {
        let tx = self.0.unchecked_transaction()?;
        let replica = require_replica(&tx, share)?;
        let entries = paths::files(&tx)?;
        check_namespace(
            entries.iter().map(|file| file.path.as_str()),
            std::iter::empty(),
        )?;
        Ok((
            replica,
            if original {
                Self::read_view(&tx)?.base(entries)
            } else {
                entries
            },
        ))
    }

    pub fn readable_entry(&self, share: ShareId, path: &str, hash: &str) -> Result<FileEntry> {
        let tx = self.0.unchecked_transaction()?;
        require_replica(&tx, share)?;
        let (_, entry) = lookup(&tx, path).map_err(|error| {
            if error.downcast_ref::<rusqlite::Error>().is_some() {
                error
            } else {
                StaleFile.into()
            }
        })?;
        let released: bool = tx.query_row(
            "SELECT EXISTS (SELECT 1 FROM released_files WHERE path = ?1 AND hash = ?2)",
            params![entry.path, entry.hash],
            |row| row.get(0),
        )?;
        if released || entry.hash != hash {
            return Err(StaleFile.into());
        }
        Ok(entry)
    }

    pub fn replica_file(
        &self,
        share: ShareId,
        path: &str,
        hash: &str,
    ) -> Result<(FileEntry, File)> {
        let entry = self.readable_entry(share, path, hash)?;
        let Some(file) = local_body(&self.1, &entry, self.storage_config()?.kind)? else {
            return Err(StaleFile.into());
        };
        Ok((entry, file))
    }

    pub fn reserve_replica(&self, share: ShareId, path: &str, hash: &str) -> Result<()> {
        require_replica(&self.0, share)?;
        let (_, entry) = self.lookup(path)?;
        ensure!(
            entry.hash == hash && !self.is_released(&entry)?,
            "the requested version is unavailable"
        );
        let cache = self.1.join("cache");
        let body = cache.join(hash);
        if crate::storage::verified_cached_body(&body, &entry)?.is_none() {
            ensure!(
                self.1.file_name().is_some_and(|name| name == ".RustSync"),
                "the cached copy is missing"
            );
            let root = Dir::open_ambient_dir(
                self.1.parent().context("missing folder root")?,
                ambient_authority(),
            )?;
            ensure!(
                root.canonicalize(path)? == Path::new(path),
                "invalid local replica path"
            );
            fs::create_dir_all(&cache)?;
            let mut staged = NamedTempFile::new_in(&cache)?;
            let file = root.open(path)?;
            ensure!(
                file.metadata()?.is_file(),
                "the complete replica is not a file"
            );
            use std::io::Read;
            io::copy(&mut file.take(entry.size + 1), staged.as_file_mut())?;
            ensure!(
                crate::storage::verified_cached_body(staged.path(), &entry)?.is_some(),
                "the replica differs from the requested version"
            );
            staged.as_file().sync_all()?;
            staged.persist(&body)?;
        }
        self.set_hold(path, hash, true)
    }

    pub fn replica_preview(&self, share: ShareId, hash: &str) -> Result<Vec<u8>> {
        let tx = self.0.unchecked_transaction()?;
        require_replica(&tx, share)?;
        let indexed: bool = tx.query_row(
            "SELECT EXISTS (SELECT 1 FROM file_previews WHERE hash = ?1)",
            [hash],
            |row| row.get(0),
        )?;
        ensure!(indexed, "thumbnail is not in the signed index");
        thumbnail::read(&self.1, hash)
    }

    pub fn origin_revision(&self, share: ShareId, digest: [u8; 32]) -> Result<i64> {
        Ok(self.0.query_row(
            "INSERT INTO origin_revisions VALUES (?1, ?2, 1) ON CONFLICT(share) DO UPDATE SET
               revision = revision + (origin_revisions.digest <> excluded.digest), digest = excluded.digest
               RETURNING revision",
            params![share, digest], |row| row.get(0),
        )?)
    }

    pub fn forget_peer(&mut self, share: ShareId, device: &str) -> Result<()> {
        let label = crate::presence::share_label(share);
        let tx = self
            .0
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let routes = tx.execute(
            "DELETE FROM peer_routes WHERE share=?1 AND member=?2",
            params![share, device],
        )?;
        let reports = tx.execute(
            "DELETE FROM inventory_times WHERE share=?1 AND device=?2",
            params![label, device],
        )?;
        let copies = tx.execute(
            "DELETE FROM device_inventory WHERE share=?1 AND device=?2",
            params![label, device],
        )?;
        ensure!(routes + reports + copies > 0, "此设备已移除或不属于该共享");
        tx.execute(
            "INSERT OR IGNORE INTO forgotten_peers VALUES (?1, ?2)",
            params![label, device],
        )?;
        tx.commit()?;
        Ok(())
    }

    // Only an authenticated session with the member can undo a local removal.
    // Routes and inventories relayed by other devices are not proof of life.
    pub fn peer_connected(&self, share: ShareId, device: EndpointId) -> Result<()> {
        let label = crate::presence::share_label(share);
        let id = device.to_string();
        if self.0.query_row(
            "SELECT EXISTS(SELECT 1 FROM forgotten_peers WHERE share=?1 AND device=?2)",
            params![label, id],
            |r| r.get::<_, bool>(0),
        )? {
            self.0.execute(
                "DELETE FROM forgotten_peers WHERE share=?1 AND device=?2",
                params![label, id],
            )?;
        }
        Ok(())
    }

    pub fn remember_routes(
        &mut self,
        origin: EndpointId,
        share: ShareId,
        routes: &[Route],
    ) -> Result<()> {
        ensure!(routes.len() <= peer::MAX_ROUTES, "too many peer routes");
        let tx = self
            .0
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        {
            let mut save = tx.prepare(
                "INSERT INTO peer_routes VALUES (?1, ?2, ?3, ?4) ON CONFLICT(share, member)
                 DO UPDATE SET issued = excluded.issued, payload = excluded.payload
                 WHERE excluded.issued > peer_routes.issued",
            )?;
            let forgotten = forgotten_peers(&tx, &crate::presence::share_label(share))?;
            for route in routes {
                if !forgotten.contains(&route.ticket.member.to_string())
                    && route.verify(origin, share).is_ok()
                {
                    save.execute(params![
                        share,
                        route.ticket.member.to_string(),
                        route.announcement.issued,
                        serde_json::to_string(route)?
                    ])?;
                }
            }
        }
        tx.execute(
            "DELETE FROM peer_routes WHERE share = ?1 AND rowid NOT IN (
                SELECT rowid FROM peer_routes WHERE share = ?1 ORDER BY issued DESC, member LIMIT ?2
             )",
            params![share, peer::MAX_ROUTES as i64],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn member_names(
        &self,
        origin: EndpointId,
        share: ShareId,
    ) -> Result<BTreeMap<String, String>> {
        member_names(&self.0, origin, share)
    }

    pub fn routes(&self, share: ShareId) -> Result<Vec<Route>> {
        read_routes(&self.0, share)
    }

    pub fn check_index(&self, peer: Peer, expected: &[FileEntry]) -> Result<()> {
        let tx = self.0.unchecked_transaction()?;
        let same_source: bool = tx.query_row(
            "SELECT EXISTS (SELECT 1 FROM source WHERE peer = ?1)",
            [peer.to_string()],
            |row| row.get(0),
        )?;
        let mut statement = tx.prepare("SELECT path, size, hash FROM files ORDER BY path")?;
        let mut rows = statement.query([])?;
        let changed = || anyhow::anyhow!("the folder index changed during sync; retry folder sync");
        ensure!(same_source, changed());
        for entry in expected {
            let row = rows.next()?.ok_or_else(changed)?;
            ensure!(
                row.get_ref(0)?.as_str()? == entry.path
                    && row.get::<_, i64>(1)? as u64 == entry.size
                    && row.get_ref(2)?.as_str()? == entry.hash,
                changed()
            );
        }
        ensure!(rows.next()?.is_none(), changed());
        Ok(())
    }

    pub fn download_sources(
        &self,
        peer: Peer,
        expected: &FileEntry,
    ) -> Result<(Option<Replica>, Option<PathBuf>)> {
        let tx = self.0.unchecked_transaction()?;
        let (current, entry) = lookup(&tx, &expected.path)?;
        ensure!(
            current == peer,
            "the selected publisher changed during download"
        );
        if entry.hash != expected.hash || entry.size != expected.size {
            return Err(StaleFile.into());
        }
        let hash: Option<String> = tx
            .query_row(
                "SELECT hash FROM delta_bases WHERE path = ?1",
                [&expected.path],
                |row| row.get(0),
            )
            .optional()?;
        let basis = hash
            .filter(|hash| validate_hash(hash).is_ok())
            .map(|hash| self.1.join("cache").join(hash));
        Ok((read_replica(&tx)?, basis))
    }

    pub fn source(&self) -> Result<Option<Peer>> {
        let peer: Option<String> = self
            .0
            .query_row("SELECT peer FROM source", [], |row| row.get(0))
            .optional()?;
        peer.map(|peer| peer.parse()).transpose()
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
            current_peer == peer,
            "the selected publisher changed during download"
        );
        if current.hash != entry.hash || current.size != entry.size {
            return Err(StaleFile.into());
        }
        let path = state.join("cache").join(&entry.hash);
        match downloaded {
            Some(temp) => {
                temp.persist(&path).context("publish verified cache file")?;
            }
            None if !body_is_valid(&path, entry)? => return Ok(None),
            None => {}
        }
        tx.execute("DELETE FROM delta_bases WHERE path = ?1", [&entry.path])?;
        tx.execute(
            "DELETE FROM released_files WHERE path = ?1 AND hash = ?2",
            params![entry.path, entry.hash],
        )?;
        tx.commit()?;
        Ok(Some(path))
    }

    pub fn dimensions(&self, hash: &str) -> Result<Option<[u32; 2]>> {
        Ok(self
            .0
            .query_row(
                "SELECT width, height FROM image_metadata WHERE hash = ?1",
                [hash],
                |row| Ok([row.get(0)?, row.get(1)?]),
            )
            .optional()?)
    }

    pub fn index_image(&self, root: &Dir, file: &FileEntry) -> Result<()> {
        if self.dimensions(&file.hash)?.is_none()
            && let Some((width, height)) = thumbnail::dimensions(root, file)
        {
            self.save_dimensions(&file.hash, [width, height])?;
        }
        Ok(())
    }

    pub fn save_dimensions(&self, hash: &str, [width, height]: [u32; 2]) -> Result<()> {
        ensure!(width > 0 && height > 0, "invalid image dimensions");
        self.0.execute(
            "INSERT OR IGNORE INTO image_metadata VALUES (?1, ?2, ?3)",
            params![hash, width, height],
        )?;
        Ok(())
    }

    pub fn clear_image_metadata(&self) -> Result<()> {
        self.0.execute("DELETE FROM image_metadata", [])?;
        Ok(())
    }

    pub fn begin_rename(&self, plan: &crate::rename::Pending) -> Result<()> {
        self.0.execute(
            "INSERT INTO pending_rename VALUES(1,?1,0)",
            [serde_json::to_string(plan)?],
        )?;
        Ok(())
    }

    pub fn pending_rename(&self) -> Result<Option<(crate::rename::Pending, bool)>> {
        let pending = self
            .0
            .query_row(
                "SELECT payload,published FROM pending_rename WHERE id=1",
                [],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, bool>(1)?)),
            )
            .optional()?;
        pending
            .map(|(json, done)| Ok((serde_json::from_str(&json)?, done)))
            .transpose()
    }

    pub fn finish_rename(&self) -> Result<()> {
        self.0
            .execute("DELETE FROM pending_rename WHERE id=1", [])?;
        Ok(())
    }

    pub fn rename_materialized(&mut self, source: &str, destination: &str) -> Result<()> {
        let tx = self
            .0
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        Self::move_materialized(&tx, source, destination, None)?;
        tx.commit()?;
        Ok(())
    }

    fn move_materialized(
        tx: &Connection,
        source: &str,
        destination: &str,
        trees: Option<&BTreeMap<String, String>>,
    ) -> Result<()> {
        let original = read_storage(tx)?;
        let mut storage = original.clone();
        if let Some(trees) = trees
            && !storage.view_dirs.is_empty()
        {
            for (path, (id, version)) in std::mem::take(&mut storage.view_dirs) {
                if path == source || path.starts_with(&format!("{source}/")) {
                    let new = format!("{destination}{}", &path[source.len()..]);
                    if let Some(version) = trees.get(&new) {
                        storage.view_dirs.insert(new, (id, version.clone()));
                    }
                } else {
                    storage.view_dirs.insert(path, (id, version));
                }
            }
        }
        for (path, hash) in read_materialized(tx)? {
            if path == source || path.starts_with(&format!("{source}/")) {
                let new_path = format!("{destination}{}", &path[source.len()..]);
                if storage.kind == Some(crate::StorageKind::Blocks) {
                    storage.view_moves.remove(&path);
                    storage
                        .view_moves
                        .insert(new_path.clone(), (path.clone(), hash.clone()));
                    storage.view_deletes.remove(&path);
                }
                tx.execute("DELETE FROM materialized_files WHERE path = ?1", [&path])?;
                tx.execute(
                    "INSERT OR REPLACE INTO materialized_files VALUES (?1, ?2)",
                    params![new_path, hash],
                )?;
            }
        }
        storage.rename(source, destination);
        settings::write(tx, &original, &storage)?;
        Ok(())
    }

    pub fn load_storage(&self) -> Result<crate::storage::Storage> {
        read_storage(&self.0)
    }

    pub fn update_storage(
        &mut self,
        update: impl FnOnce(&mut crate::storage::Storage),
    ) -> Result<()> {
        let tx = self
            .0
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let original = read_storage(&tx)?;
        let mut storage = original.clone();
        update(&mut storage);
        settings::write(&tx, &original, &storage)?;
        tx.commit()?;
        Ok(())
    }

    // Replace the full path/hash set, including an explicitly empty report.
    // A missed poll must never erase another member's last known inventory.
    pub fn save_reports(&self, share: &str, reports: &Reports) -> Result<()> {
        if reports.copies.is_empty() {
            return Ok(());
        }
        // Incoming and outgoing inventories can be saved concurrently. Reserve
        // the writer before reading forgotten peers so SQLite can wait for a
        // competing writer instead of failing a read-to-write lock upgrade.
        let tx = rusqlite::Transaction::new_unchecked(&self.0, TransactionBehavior::Immediate)?;
        let forgotten = forgotten_peers(&tx, share)?;
        for (device, files) in &reports.copies {
            if forgotten.contains(device) {
                continue;
            }
            let time = reports.times.get(device).copied().unwrap_or_default();
            let payload = serde_json::to_string(files)?;
            tx.execute(
                "INSERT INTO device_inventory VALUES (?1, ?2, ?3)
                 ON CONFLICT(share, device) DO UPDATE SET files = excluded.files
                 WHERE files <> excluded.files",
                params![share, device, payload],
            )?;
            // Heartbeats should not rewrite large JSON payloads.
            tx.execute(
                "INSERT INTO inventory_times VALUES (?1, ?2, ?3)
                 ON CONFLICT(share, device) DO UPDATE SET reported_ms = excluded.reported_ms
                 WHERE reported_ms <> excluded.reported_ms",
                params![share, device, i64::try_from(time)?],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn reports(&self, share: &str) -> Result<Reports> {
        let mut reports = Reports::default();
        let mut statement = self
            .0
            .prepare("SELECT device, reported_ms, files FROM device_inventory JOIN inventory_times USING (share, device) WHERE share = ?1")?;
        let mut rows = statement.query([share])?;
        while let Some(row) = rows.next()? {
            let device: String = row.get(0)?;
            reports
                .times
                .insert(device.clone(), u64::try_from(row.get::<_, i64>(1)?)?);
            reports
                .copies
                .insert(device, serde_json::from_str(&row.get::<_, String>(2)?)?);
        }
        Ok(reports)
    }

    pub fn evicted(&self) -> Result<BTreeMap<String, (FileEntry, EndpointId)>> {
        let mut query = self
            .0
            .prepare("SELECT path, payload, holder FROM origin_evicted")?;
        let rows = query.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        })?;
        rows.map(|item| {
            let (path, data, holder) = item?;
            let entry: FileEntry = serde_json::from_str(&data)?;
            entry.validate()?;
            ensure!(path == entry.path, "invalid released path");
            Ok((path, (entry, holder.parse()?)))
        })
        .collect()
    }

    pub fn set_evicted(&self, entry: &FileEntry, holder: EndpointId) -> Result<()> {
        self.0.execute(
            "INSERT OR REPLACE INTO origin_evicted VALUES (?1, ?2, ?3)",
            params![
                entry.path,
                serde_json::to_string(entry)?,
                holder.to_string()
            ],
        )?;
        Ok(())
    }

    pub fn finish_restore(&self, entry: &FileEntry, holder: EndpointId) -> Result<()> {
        let tx = self.0.unchecked_transaction()?;
        tx.execute(
            "INSERT OR REPLACE INTO pending_unholds VALUES (?1, ?2, ?3, ?4)",
            params![
                entry.path,
                entry.hash,
                holder.to_string(),
                serde_json::to_string(entry)?
            ],
        )?;
        self.clear_evicted(&entry.path)?;
        tx.commit()?;
        Ok(())
    }

    pub fn pending_unholds(&self) -> Result<Vec<(FileEntry, EndpointId)>> {
        let mut statement = self
            .0
            .prepare("SELECT payload, holder FROM pending_unholds")?;
        let mut rows = statement.query([])?;
        let mut pending = Vec::new();
        while let Some(row) = rows.next()? {
            let entry: FileEntry = serde_json::from_str(&row.get::<_, String>(0)?)?;
            entry.validate()?;
            pending.push((entry, row.get::<_, String>(1)?.parse()?));
        }
        Ok(pending)
    }

    pub fn forget_unhold(&self, entry: &FileEntry, holder: EndpointId) -> Result<()> {
        self.0.execute(
            "DELETE FROM pending_unholds WHERE path=?1 AND hash=?2 AND holder=?3",
            params![entry.path, entry.hash, holder.to_string()],
        )?;
        Ok(())
    }

    pub fn clear_evicted(&self, path: &str) -> Result<()> {
        self.0
            .execute("DELETE FROM origin_evicted WHERE path = ?1", [path])?;
        Ok(())
    }

    pub fn set_hold(&self, path: &str, hash: &str, hold: bool) -> Result<()> {
        if hold {
            self.0.execute(
                "INSERT OR IGNORE INTO replica_holds VALUES (?1, ?2)",
                params![hash, path],
            )?;
        } else {
            self.0.execute(
                "DELETE FROM replica_holds WHERE hash = ?1 AND path = ?2",
                params![hash, path],
            )?;
        }
        Ok(())
    }

    pub(crate) fn cache_reserved(&self, hash: &str) -> Result<bool> {
        Ok(self.0.query_row(
            "SELECT EXISTS(SELECT 1 FROM replica_holds WHERE hash=?1) OR EXISTS(SELECT 1 FROM delta_bases WHERE hash=?1)",
            [hash], |r| r.get(0))?)
    }

    pub fn is_held(&self, hash: &str) -> Result<bool> {
        Ok(self.0.query_row(
            "SELECT EXISTS (SELECT 1 FROM replica_holds WHERE hash = ?1)",
            [hash],
            |row| row.get(0),
        )?)
    }

    pub fn sync_mode(&self) -> Result<SyncMode> {
        let stored: Option<String> = self
            .0
            .query_row(
                "SELECT mode FROM sync_preferences WHERE id = 1",
                [],
                |row| row.get(0),
            )
            .optional()?;
        Ok(stored
            .map(|mode| serde_json::from_str(&mode))
            .transpose()?
            .unwrap_or_default())
    }

    fn require_selective(db: &Connection) -> Result<()> {
        let mode: Option<String> = db
            .query_row("SELECT mode FROM sync_preferences WHERE id=1", [], |r| {
                r.get(0)
            })
            .optional()?;
        ensure!(
            mode == Some(serde_json::to_string(&SyncMode::Selective)?),
            "全量同步不能释放本机副本"
        );
        Ok(())
    }

    pub fn set_sync_mode(&self, mode: SyncMode) -> Result<()> {
        if mode == SyncMode::Full && mode != self.sync_mode()? {
            self.clear_working_copy()?;
        }
        self.0.execute(
            "INSERT OR REPLACE INTO sync_preferences VALUES (1, ?1)",
            [serde_json::to_string(&mode)?],
        )?;
        Ok(())
    }

    pub fn backup_deleted(&self) -> Result<bool> {
        Ok(self
            .0
            .query_row(
                "SELECT backup_deleted FROM folder_preferences WHERE id = 1",
                [],
                |row| row.get(0),
            )
            .optional()?
            .unwrap_or(true))
    }

    pub fn set_backup_deleted(&self, enabled: bool) -> Result<()> {
        self.0.execute(
            "INSERT OR REPLACE INTO folder_preferences VALUES (1, ?1)",
            [enabled],
        )?;
        Ok(())
    }

    // The sync baseline also includes files deliberately released by the user.
    // Only resident revisions may be re-encoded or included in local snapshots.
    pub fn is_resident(&self, entry: &FileEntry) -> Result<bool> {
        Ok(self.0.query_row(
            "SELECT EXISTS (SELECT 1 FROM materialized_files WHERE path=?1 AND hash=?2)
        AND NOT EXISTS(SELECT 1 FROM released_files WHERE path=?1 AND hash=?2)",
            params![entry.path, entry.hash],
            |row| row.get(0),
        )?)
    }

    // Matching bytes may be reused, but never infer a rename or a version
    // family from the hash. Each path has its own signed identity.
    pub(crate) fn matching_working_body(&self, entry: &FileEntry) -> Result<Option<File>> {
        let mut query = self.0.prepare(
            "SELECT path FROM materialized_files AS m
            WHERE hash=?1 AND path<>?2 AND NOT EXISTS
            (SELECT 1 FROM released_files WHERE path=m.path AND hash=m.hash)",
        )?;
        for path in query.query_map(params![entry.hash, entry.path], |r| r.get::<_, String>(0))? {
            if let Ok(Some(file)) = working_body(&self.1, &path?, &entry.hash, entry.size) {
                return Ok(Some(file));
            }
        }
        Ok(None)
    }

    // get_with_stats promises a cache path. A plain installation can retire
    // that path while the exact revision remains resident in the working tree.
    pub(crate) fn stage_download_body(&self, entry: &FileEntry) -> Result<Option<NamedTempFile>> {
        if self.is_resident(entry)?
            && let Ok(Some(file)) = working_body(&self.1, &entry.path, &entry.hash, entry.size)
        {
            return self.stage_verified_copy(entry, file).map(Some);
        }
        self.stage_matching_body(entry)
    }

    pub(crate) fn stage_matching_body(&self, entry: &FileEntry) -> Result<Option<NamedTempFile>> {
        let Some(file) = self.matching_working_body(entry)? else {
            return crate::blocks::online::stage_archive(&self.1, entry);
        };
        self.stage_verified_copy(entry, file).map(Some)
    }

    fn stage_verified_copy(&self, entry: &FileEntry, file: File) -> Result<NamedTempFile> {
        let cache = self.1.join("cache");
        std::fs::create_dir_all(&cache)?;
        let mut staged = NamedTempFile::new_in(cache)?;
        crate::blocks::copy_checked(file, staged.as_file_mut(), &entry.hash, entry.size)?;
        Ok(staged)
    }

    // Under the replication lock. Commit the idempotent head change first,
    // then clear only the intent we actually processed.
    pub(crate) fn split_packed_replacements(&self) -> Result<()> {
        let rows = self
            .0
            .prepare("SELECT path,old_hash,identity FROM packed_replacements")?
            .query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, Vec<u8>>(2)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        if rows.is_empty() {
            return Ok(());
        }
        let view = self.member_view()?;
        let mut db = crate::blocks::open(&self.1)?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        for (path, old, id) in &rows {
            if let Some(file) = view
                .pending
                .get(path)
                .filter(|c| c.identity().as_slice() == id)
                .and_then(|c| c.file.as_ref())
            {
                if file.hash == *old {
                    // Live version ids are monotonic. Reuse the verified parts,
                    // but never inherit retired versions of the former file.
                    tx.execute(
                        "UPDATE version_family SET family=version WHERE version IN
                        (SELECT id FROM versions WHERE current=1 AND path=?1 AND hash=?2)",
                        params![path, old],
                    )?;
                } else {
                    tx.execute(
                        "UPDATE versions SET current=0 WHERE current=1 AND path=?1 AND hash=?2",
                        params![path, old],
                    )?;
                }
            }
        }
        tx.commit()?;
        let ack = self.0.unchecked_transaction()?;
        for (path, _, id) in rows {
            ack.execute(
                "DELETE FROM packed_replacements WHERE path=?1 AND identity=?2",
                params![path, id],
            )?;
        }
        ack.commit()?;
        Ok(())
    }

    pub(crate) fn release_recorded(&self, path: &str, hash: &str) -> Result<bool> {
        Ok(self.0.query_row(
            "SELECT EXISTS(SELECT 1 FROM released_files WHERE path=?1 AND hash=?2)",
            params![path, hash],
            |r| r.get(0),
        )?)
    }

    pub fn resident_files(&self) -> Result<BTreeMap<String, String>> {
        let mut query = self.0.prepare(
            "SELECT path, hash FROM materialized_files AS m WHERE NOT EXISTS
             (SELECT 1 FROM released_files WHERE path=m.path AND hash=m.hash)",
        )?;
        Ok(query
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?)
    }

    /// Conversion and repository removal need every resident head, including
    /// its timestamps. A stale manifest row must fail the whole operation,
    /// so keep unmatched rows in the result and check them explicitly.
    pub(crate) fn resident_entries(&self) -> Result<Vec<FileEntry>> {
        let mut query = self.0.prepare(
            "SELECT m.path, f.size, m.hash, p.hash, t.payload, f.path IS NOT NULL
             FROM materialized_files m
             LEFT JOIN files f ON f.path=m.path AND f.hash=m.hash
             LEFT JOIN file_previews p ON p.path=m.path
             LEFT JOIN file_times t ON t.path=m.path
             WHERE NOT EXISTS (SELECT 1 FROM released_files WHERE path=m.path AND hash=m.hash)
             ORDER BY m.path",
        )?;
        let mut rows = query.query([])?;
        let mut entries = Vec::new();
        while let Some(row) = rows.next()? {
            if entries.is_empty() {
                self.source()?.context("没有可用的仓库")?;
            }
            ensure!(
                row.get::<_, bool>(5)?,
                "{} 仍有待同步版本，请先完成同步",
                row.get::<_, String>(0)?
            );
            let entry = read_entry(row)?;
            entry.validate()?;
            entries.push(entry);
        }
        Ok(entries)
    }

    // Only edit ancestry, never evidence of an offline or recoverable copy.
    #[cfg(windows)]
    pub fn explorer_bases(&self) -> Result<BTreeMap<String, String>> {
        let mut query = self.0.prepare("SELECT path, hash FROM explorer_bases")?;
        let entries = query
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<BTreeMap<String, String>>>()?;
        for (path, hash) in &entries {
            validate_path(path)?;
            validate_hash(hash)?;
        }
        Ok(entries)
    }

    #[cfg(windows)]
    pub fn update_explorer_bases(&mut self, next: &BTreeMap<String, String>) -> Result<()> {
        let old = self.explorer_bases()?;
        if &old == next {
            return Ok(());
        }
        let tx = self.0.transaction()?;
        for path in old.keys().filter(|p| !next.contains_key(*p)) {
            tx.execute("DELETE FROM explorer_bases WHERE path=?1", [path])?;
        }
        for (path, hash) in next {
            if old.get(path) != Some(hash) {
                validate_path(path)?;
                validate_hash(hash)?;
                tx.execute(
                    "INSERT OR REPLACE INTO explorer_bases VALUES (?1, ?2)",
                    params![path, hash],
                )?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    pub(crate) fn materialized_hash(&self, path: &str) -> Result<Option<String>> {
        Ok(self
            .0
            .query_row(
                "SELECT hash FROM materialized_files WHERE path=?1",
                [path],
                |row| row.get(0),
            )
            .optional()?)
    }

    pub fn materialized_files(&self) -> Result<BTreeMap<String, String>> {
        read_materialized(&self.0)
    }

    pub fn working_copy(&self) -> Result<Option<String>> {
        Ok(self
            .0
            .query_row("SELECT payload FROM working_copy WHERE id=1", [], |row| {
                row.get(0)
            })
            .optional()?)
    }

    pub fn remember_working_copy(&self, payload: &str) -> Result<()> {
        self.0.execute("INSERT INTO working_copy VALUES(1,?1) ON CONFLICT(id) DO UPDATE SET payload=excluded.payload WHERE payload<>excluded.payload", [payload])?;
        Ok(())
    }

    pub fn clear_working_copy(&self) -> Result<()> {
        self.0.execute("DELETE FROM working_copy", [])?;
        Ok(())
    }

    // 外部删除只改变本机意愿，不发送墓碑，不清理尚可恢复的缓存或远端副本。
    pub(crate) fn mark_missing_online(
        &mut self,
        files: &[FileEntry],
        absent: impl Fn(&str) -> Result<bool>,
    ) -> Result<()> {
        let tx = self
            .0
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        Self::require_selective(&tx)?;
        let original = read_storage(&tx)?;
        let mut saved = original.clone();
        for file in files {
            let (_, current) = lookup(&tx, &file.path)?;
            ensure!(
                current.hash == file.hash && absent(&file.path)?,
                "文件已变化，请重新同步"
            );
            saved
                .policies
                .insert(file.path.clone(), crate::Availability::Online);
            tx.execute(
                "INSERT OR IGNORE INTO released_files VALUES (?1, ?2)",
                params![file.path, file.hash],
            )?;
        }
        settings::write(&tx, &original, &saved)?;
        tx.commit()?;
        Ok(())
    }

    /// A file contributed here has the same retention policy as a manual download.
    pub fn accept_local_copies(&mut self, files: &[FileEntry]) -> Result<()> {
        use crate::storage::Availability;
        if files.is_empty() {
            return Ok(());
        }
        let tx = self
            .0
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let original = read_storage(&tx)?;
        let mut saved = original.clone();
        let now = crate::storage::now();
        for entry in files {
            // A stale peer may have returned an older directory after our upload.
            // Never mark unconfirmed files as deletable members of that directory.
            let (_, confirmed) = lookup(&tx, &entry.path).context("等待发布端确认新增文件")?;
            ensure!(entry.hash == confirmed.hash, "等待发布端确认文件版本");
            if saved.policy(&entry.path) != Some(Availability::Pinned) {
                saved
                    .policies
                    .insert(entry.path.clone(), Availability::Offline);
            }
            saved.accessed.insert(entry.path.clone(), now);
            tx.execute("DELETE FROM released_files WHERE path=?1", [&entry.path])?;
            tx.execute(
                "INSERT OR REPLACE INTO materialized_files VALUES (?1, ?2)",
                params![entry.path, entry.hash],
            )?;
        }
        settings::write(&tx, &original, &saved)?;
        tx.commit()?;
        Ok(())
    }

    pub fn mark_materialized(&self, entry: &FileEntry) -> Result<()> {
        self.0.execute(
            "INSERT OR REPLACE INTO materialized_files VALUES (?1, ?2)",
            params![entry.path, entry.hash],
        )?;
        Ok(())
    }

    pub fn forget_materialized(&self, path: &str) -> Result<()> {
        self.0
            .execute("DELETE FROM materialized_files WHERE path = ?1", [path])?;
        Ok(())
    }

    pub(crate) fn skip_download(&self, entry: &FileEntry) -> Result<bool> {
        if self.sync_mode()? == SyncMode::Full {
            return Ok(false);
        }
        let policy = self.current_policy(&entry.path)?;
        Ok(policy == Some(crate::Availability::Online)
            || (policy != Some(crate::Availability::Pinned) && self.is_released(entry)?))
    }

    pub fn is_released(&self, entry: &FileEntry) -> Result<bool> {
        Ok(self.0.query_row(
            "SELECT EXISTS (SELECT 1 FROM released_files WHERE path = ?1 AND hash = ?2)",
            params![entry.path, entry.hash],
            |row| row.get(0),
        )?)
    }

    pub fn release(&mut self, path: &str, state: &Path) -> Result<u64> {
        self.release_checked(path, state, false, |_, _| Ok(()))
    }

    // Re-read both the version and retention policy under the same write lock
    // as release bookkeeping. A remote verification can take several seconds.
    pub fn release_checked(
        &mut self,
        path: &str,
        state: &Path,
        folder: bool,
        prepare: impl FnOnce(&FileEntry, &crate::storage::Storage) -> Result<()>,
    ) -> Result<u64> {
        let tx = self
            .0
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let (_, entry) = lookup(&tx, path)?;
        if folder {
            Self::require_selective(&tx)?;
        }
        prepare(&entry, &read_storage(&tx)?)?;
        let basis: Option<String> = tx
            .query_row(
                "DELETE FROM delta_bases WHERE path = ?1 RETURNING hash",
                [path],
                |row| row.get(0),
            )
            .optional()?;
        tx.execute(
            "INSERT OR IGNORE INTO released_files VALUES (?1, ?2)",
            params![entry.path, entry.hash],
        )?;
        let mut freed = 0;
        for hash in std::iter::once(entry.hash).chain(basis) {
            validate_hash(&hash)?;
            let retained: bool = tx.query_row(
                "SELECT EXISTS (SELECT 1 FROM delta_bases WHERE hash = ?1)
                 OR EXISTS (SELECT 1 FROM replica_holds WHERE hash = ?1)
                 OR EXISTS (
                    SELECT 1 FROM files WHERE files.hash = ?1 AND NOT EXISTS (
                        SELECT 1 FROM released_files WHERE released_files.path = files.path
                        AND released_files.hash = files.hash
                    )
                 )",
                [&hash],
                |row| row.get(0),
            )?;
            if retained
                || (state.join("blocks.sqlite3").is_file()
                    && crate::blocks::needed_by_plain_history(&crate::blocks::open(state)?, &hash)?)
            {
                continue;
            }
            let path = state.join("cache").join(hash);
            let size = fs::metadata(&path).map_or(0, |metadata| metadata.len());
            match fs::remove_file(path) {
                Ok(()) => freed += size,
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error).context("remove local file cache"),
            }
        }
        tx.commit()?;
        Ok(freed)
    }
}

fn read_predefined_hosts(db: &Connection, scope: &str, folder: &[u8]) -> Result<Vec<String>> {
    let hosts = db
        .query_row(
            "SELECT hosts FROM predefined_hosts WHERE scope = ?1 AND folder = ?2",
            params![scope, folder],
            |row| row.get::<_, String>(0),
        )
        .optional()?;
    match hosts {
        Some(hosts) => Ok(serde_json::from_str(&hosts)?),
        None => Ok(Vec::new()),
    }
}

fn write_predefined_hosts(
    db: &Connection,
    scope: &str,
    folder: &[u8],
    hosts: &[String],
) -> Result<()> {
    if hosts.is_empty() {
        db.execute(
            "DELETE FROM predefined_hosts WHERE scope = ?1 AND folder = ?2",
            params![scope, folder],
        )?;
    } else {
        db.execute(
            "INSERT OR REPLACE INTO predefined_hosts (scope, folder, hosts) VALUES (?1, ?2, ?3)",
            params![scope, folder, serde_json::to_string(hosts)?],
        )?;
    }
    Ok(())
}

/// 删除目录里不在存活集合中的内容哈希文件；best-effort，单个文件失败不影响同步。
pub(crate) fn sweep_hashed(directory: &Path, live: &BTreeSet<String>, suffix: Option<&str>) -> u64 {
    let entries = match fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return 0,
        Err(error) => {
            eprintln!("skip cleanup of {}: {error}", directory.display());
            return 0;
        }
    };
    let mut freed = 0;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        let hash = match suffix {
            Some(suffix) => name.strip_suffix(suffix),
            None => Some(name),
        };
        let Some(hash) = hash else { continue };
        if validate_hash(hash).is_err() || live.contains(hash) {
            continue;
        }
        if !entry.file_type().is_ok_and(|kind| kind.is_file()) {
            continue;
        }
        let Ok(metadata) = entry.metadata() else {
            continue;
        };
        let settled = metadata
            .modified()
            .ok()
            .and_then(|time| time.elapsed().ok())
            .is_some_and(|age| age >= GARBAGE_GRACE);
        if !settled {
            continue;
        }
        match fs::remove_file(entry.path()) {
            Ok(()) => freed += metadata.len(),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => eprintln!("keep {}: {error}", entry.path().display()),
        }
    }
    freed
}

fn read_identity(path: &Path) -> Result<Option<SecretKey>> {
    match fs::read(path) {
        Ok(bytes) => {
            ensure!(
                bytes.len() == 32,
                "device identity file is damaged ({}); delete it only if you accept re-pairing this device",
                path.display()
            );
            Ok(Some(SecretKey::from_bytes(
                &bytes.try_into().expect("length checked"),
            )))
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).context("read device identity"),
    }
}

fn persist_identity(path: &Path, bytes: &[u8; 32]) -> io::Result<()> {
    let Some(directory) = path.parent() else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "identity path has no directory",
        ));
    };
    let mut temp = NamedTempFile::new_in(directory)?;
    temp.write_all(bytes)?;
    temp.as_file().sync_all()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        temp.as_file()
            .set_permissions(fs::Permissions::from_mode(0o600))?;
    }
    temp.persist_noclobber(path)
        .map(|_| ())
        .map_err(|error| error.error)
}

fn lookup(db: &Connection, path: &str) -> Result<(Peer, FileEntry)> {
    let path = path.replace('\\', "/");
    let (peer, entry) = db
        .query_row(
            "SELECT files.path, files.size, files.hash, file_previews.hash, file_times.payload, source.peer
             FROM files CROSS JOIN source LEFT JOIN file_previews ON file_previews.path = files.path
             LEFT JOIN file_times ON file_times.path = files.path WHERE files.path = ?1",
            [&path],
            |row| Ok((row.get::<_, String>(5)?, read_entry(row)?)),
        )
        .optional()?
        .with_context(|| format!("file not found in the local index: {path:?}"))?;
    entry.validate()?;
    Ok((peer.parse()?, entry))
}

fn read_materialized(db: &Connection) -> Result<BTreeMap<String, String>> {
    let mut query = db.prepare("SELECT path, hash FROM materialized_files")?;
    Ok(query
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?)
}

fn read_config(db: &Connection) -> Result<crate::storage::Storage> {
    let data: Option<String> = db
        .query_row(
            "SELECT payload FROM storage_settings WHERE id = 1",
            [],
            |row| row.get(0),
        )
        .optional()?;
    Ok(data
        .map(|data| serde_json::from_str(&data))
        .transpose()?
        .unwrap_or_default())
}

fn read_replica(db: &Connection) -> Result<Option<Replica>> {
    let data: Option<String> = db
        .query_row("SELECT payload FROM replica", [], |row| row.get(0))
        .optional()?;
    data.map(|data| Ok(serde_json::from_str(&data)?))
        .transpose()
}

#[test]
fn inventory_waits_for_an_existing_writer() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let reader = Catalog::open(tmp.path())?;
    let writer = Catalog::open(tmp.path())?;
    writer.0.execute_batch("BEGIN IMMEDIATE")?;
    let release = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(150));
        writer.0.execute_batch("COMMIT")
    });
    let mut reports = Reports::default();
    reports.copies.insert("phone".into(), BTreeMap::new());
    reports.times.insert("phone".into(), 42);
    let saved = reader.save_reports("share", &reports);
    release.join().unwrap()?;
    saved?;
    assert_eq!(reader.reports("share")?.times["phone"], 42);
    Ok(())
}

#[test]
fn forgotten_peer_resists_gossip_after_restart_and_is_scoped() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let key = SecretKey::generate();
    let member = SecretKey::generate();
    let device = member.public().to_string();
    let share = [3; 32];
    let label = crate::presence::share_label(share);
    let other = crate::presence::share_label([4; 32]);
    let route = Route {
        ticket: peer::Ticket::issue(&key, share, member.public())?,
        announcement: peer::Announcement::new(
            &member,
            key.public(),
            peer::Addresses {
                address: "127.0.0.1:1234".parse()?,
                alternatives: vec![],
            },
            Some("phone"),
        )?,
    };
    let routes = [route];
    let mut reports = Reports::default();
    reports.copies.insert(
        device.clone(),
        BTreeMap::from([("file".into(), "hash".into())]),
    );
    reports.times.insert(device.clone(), 42);
    let mut catalog = Catalog::open(tmp.path())?;
    catalog.remember_routes(key.public(), share, &routes)?;
    catalog.save_reports(&label, &reports)?;
    catalog.save_reports(&other, &reports)?;
    assert_eq!(catalog.routes(share)?.len(), 1);
    catalog.forget_peer(share, &device)?;
    drop(catalog);
    let mut catalog = Catalog::open(tmp.path())?;
    catalog.remember_routes(key.public(), share, &routes)?;
    catalog.save_reports(&label, &reports)?;
    assert!(catalog.routes(share)?.is_empty());
    assert!(catalog.reports(&label)?.copies.is_empty());
    assert_eq!(catalog.reports(&other)?.times[&device], 42);
    catalog.peer_connected(share, member.public())?;
    catalog.remember_routes(key.public(), share, &routes)?;
    catalog.save_reports(&label, &reports)?;
    assert_eq!(catalog.routes(share)?.len(), 1);
    assert_eq!(catalog.reports(&label)?.times[&device], 42);
    Ok(())
}

fn forgotten_peers(db: &Connection, label: &str) -> Result<BTreeSet<String>> {
    let mut query = db.prepare("SELECT device FROM forgotten_peers WHERE share=?1")?;
    Ok(query
        .query_map([label], |row| row.get(0))?
        .collect::<rusqlite::Result<_>>()?)
}

fn member_names(
    db: &Connection,
    origin: EndpointId,
    share: ShareId,
) -> Result<BTreeMap<String, String>> {
    Ok(read_routes(db, share)?
        .into_iter()
        .filter_map(|route| {
            route.verify(origin, share).ok()?;
            let member = route.ticket.member;
            Some((member.to_string(), route.announcement.name(origin, member)?))
        })
        .collect())
}

fn read_routes(db: &Connection, share: ShareId) -> Result<Vec<Route>> {
    let mut statement = db
        .prepare("SELECT payload FROM peer_routes WHERE share = ?1 ORDER BY issued DESC, member")?;
    let rows = statement.query_map([share], |row| row.get::<_, String>(0))?;
    rows.map(|row| Ok(serde_json::from_str(&row?)?)).collect()
}

fn read_replica_owner(db: &Connection) -> Result<Option<(Peer, Replica)>> {
    let source: Option<String> = db
        .query_row("SELECT peer FROM source", [], |row| row.get(0))
        .optional()?;
    match (source, read_replica(db)?) {
        (Some(source), Some(replica)) => Ok(Some((source.parse()?, replica))),
        _ => Ok(None),
    }
}

fn require_replica(db: &Connection, share: ShareId) -> Result<Replica> {
    let replica = read_replica(db)?.context("no active shared replica")?;
    ensure!(
        replica.ticket.share == share,
        "this share is no longer active"
    );
    Ok(replica)
}

pub(crate) fn body_is_valid(path: &Path, entry: &FileEntry) -> Result<bool> {
    Ok(crate::storage::verified_cached_body(path, entry)?.is_some())
}

pub(crate) fn local_body(
    state: &Path,
    entry: &FileEntry,
    kind: Option<crate::StorageKind>,
) -> Result<Option<File>> {
    crate::storage::backend(kind).open_body(state, entry)
}

// Only reuse a hash verified during this registration. A restored mtime
// alone cannot hide an edit because the OS change time must also match.
pub(crate) fn verified_working_copy(
    state: &Path,
    root: &Dir,
    entry: &FileEntry,
    previous: &BTreeMap<String, (String, ScanStamp)>,
    next: &mut BTreeMap<String, (String, ScanStamp)>,
) -> Result<bool> {
    let path = Path::new(&entry.path);
    let meta = root.symlink_metadata(path)?;
    if !meta.is_file() || needs_recall(&meta) || meta.len() != entry.size {
        return Ok(false);
    }
    let stamp = meta.modified().ok().and_then(|modified| {
        Some(ScanStamp {
            modified: modified.into_std(),
            created: meta.created().ok().map(|t| t.into_std()),
            changed: change_time(root, path.as_os_str(), &meta)?,
        })
    });
    let unchanged = previous
        .get(&entry.path)
        .is_some_and(|(hash, old)| hash == &entry.hash && Some(*old) == stamp);
    if !unchanged && working_body(state, &entry.path, &entry.hash, entry.size)?.is_none() {
        return Ok(false);
    }
    if let Some(stamp) = stamp {
        next.insert(entry.path.clone(), (entry.hash.clone(), stamp));
    }
    Ok(true)
}

#[test]
fn copy_report_rechecks_equal_length_edits_with_restored_mtime() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let root = Dir::open_ambient_dir(tmp.path(), ambient_authority())?;
    let state = tmp.path().join(".RustSync");
    let path = tmp.path().join("doc");
    fs::write(&path, b"old")?;
    let modified = fs::metadata(&path)?.modified()?;
    let entry = scan_tree(&root, None, true)?.remove("doc").unwrap();
    let mut verified = BTreeMap::new();
    assert!(verified_working_copy(
        &state,
        &root,
        &entry,
        &BTreeMap::new(),
        &mut verified
    )?);
    std::thread::sleep(Duration::from_millis(20));
    fs::write(&path, b"new")?;
    File::options()
        .write(true)
        .open(&path)?
        .set_modified(modified)?;
    let mut next = BTreeMap::new();
    assert!(!verified_working_copy(
        &state, &root, &entry, &verified, &mut next
    )?);
    assert!(next.is_empty());
    Ok(())
}

// Only an unchanged, resident regular file can serve a signed revision.
// Never hydrate a placeholder or follow a redirected component.
pub(crate) fn working_body(
    state: &Path,
    path: &str,
    hash: &str,
    size: u64,
) -> Result<Option<File>> {
    validate_path(path)?;
    ensure!(
        state.file_name().is_some_and(|n| n == ".RustSync"),
        "invalid repository root"
    );
    let root = Dir::open_ambient_dir(state.parent().context("missing root")?, ambient_authority())?;
    let meta = match root.symlink_metadata(path) {
        Ok(m) => m,
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) =>
        {
            return Ok(None);
        }
        Err(e) => return Err(e.into()),
    };
    if !meta.is_file()
        || needs_recall(&meta)
        || meta.len() != size
        || root.canonicalize(path)? != Path::new(path)
    {
        return Ok(None);
    }
    let mut opts = cap_std::fs::OpenOptions::new();
    opts.read(true);
    #[cfg(windows)]
    {
        use cap_std::fs::OpenOptionsExt;
        opts.share_mode(windows_sys::Win32::Storage::FileSystem::FILE_SHARE_READ);
    }
    let mut file = root.open_with(path, &opts)?.into_std();
    let mut digest = blake3::Hasher::new();
    digest.update_reader(&mut file)?;
    if digest.finalize().to_hex().as_str() != hash {
        return Ok(None);
    }
    file.rewind()?;
    Ok(Some(file))
}

fn read_entry(row: &rusqlite::Row<'_>) -> rusqlite::Result<FileEntry> {
    let size: i64 = row.get(1)?;
    Ok(FileEntry {
        path: row.get(0)?,
        size: u64::try_from(size).map_err(|_| rusqlite::Error::IntegralValueOutOfRange(1, size))?,
        hash: row.get(2)?,
        preview_hash: row.get(3)?,
        times: row
            .get::<_, Option<String>>(4)?
            .map(|payload| {
                serde_json::from_str(&payload).map_err(|error| {
                    rusqlite::Error::FromSqlConversionFailure(
                        4,
                        rusqlite::types::Type::Text,
                        Box::new(error),
                    )
                })
            })
            .transpose()?,
        scan: None,
    })
}
