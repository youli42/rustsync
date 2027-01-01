mod batch;
mod bulk;
#[cfg(windows)]
mod cloud_install;
mod directories_sync;
mod external;
mod layout;
mod previews;
#[cfg(any(windows, target_os = "linux", target_os = "android"))]
pub(crate) mod resources;
mod view;
use crate::StorageKind;
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File, FileTimes},
    io,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

use anyhow::{Context, Result, ensure};
use cap_std::{ambient_authority, fs::Dir};
use serde::{Deserialize, Serialize};
use tempfile::NamedTempFile;

use crate::{
    Availability, FolderSyncReport, IndexSnapshot, Receiver, ReplicaRegistration, StorageOptions,
    catalog::{Catalog, CatalogLock, FileEntry},
    storage::{self, Storage},
};

const METADATA: &str = ".RustSync";

#[derive(Debug)]
pub(crate) struct MissingBody;

impl std::fmt::Display for MissingBody {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("目前没有可用的文件副本，请等待持有该版本的设备上线")
    }
}

impl std::error::Error for MissingBody {}

pub(crate) fn metadata_directory(directory: &Path) -> Result<PathBuf> {
    let directory = directory.canonicalize().context("resolve sync folder")?;
    let state = directory.join(METADATA);
    match fs::create_dir(&state) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error).context("create folder metadata directory"),
    }
    let metadata = fs::symlink_metadata(&state)?;
    ensure!(
        metadata.is_dir() && !metadata.is_symlink() && state.canonicalize()? == state,
        "invalid folder metadata directory"
    );
    Ok(state)
}

pub(crate) fn directories(root: &Dir) -> Result<Vec<String>> {
    let mut found = Vec::new();
    let mut unvisited = vec![(root.try_clone()?, String::new())];
    while let Some((directory, prefix)) = unvisited.pop() {
        for entry in directory.entries()? {
            let entry = entry?;
            let name = entry.file_name();
            let Some(name) = name.to_str() else { continue };
            if crate::catalog::validate_path(name).is_err()
                || !entry.file_type().is_ok_and(|kind| kind.is_dir())
            {
                continue;
            }
            let path = if prefix.is_empty() {
                name.to_owned()
            } else {
                format!("{prefix}/{name}")
            };
            if let Ok(child) = directory.open_dir(name) {
                found.push(path.clone());
                unvisited.push((child, path));
            }
        }
    }
    found.sort_unstable();
    Ok(found)
}

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SyncMode {
    #[default]
    Full,
    Selective,
}

pub struct FolderReplica {
    pub directory: PathBuf,
    receiver: Receiver,
    downloads: crate::transfer::Downloads,
    range_reads: tokio::sync::Mutex<()>,
    local_index: Arc<Mutex<BTreeMap<String, FileEntry>>>,
    #[cfg(feature = "media-library")]
    pub(crate) media_cache: Mutex<crate::plugins::library::MediaCache>,
}

impl FolderReplica {
    /// Inspect a saved root without recreating missing metadata. Older clients
    /// could leave an initialized but unpaired catalog after a failed restore.
    pub fn missing_membership(directory: &Path) -> Result<bool> {
        let Some(catalog) = Self::saved_catalog(directory)? else {
            return Ok(true);
        };
        Ok(catalog.source()?.is_none())
    }

    fn saved_catalog(directory: &Path) -> Result<Option<Catalog>> {
        ensure!(
            directory.canonicalize()? == directory && directory.is_dir(),
            "目录已变化"
        );
        fs::read_dir(directory)?.next().transpose()?;
        let state = directory.join(METADATA);
        match fs::symlink_metadata(&state) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
            Ok(meta) => ensure!(
                meta.is_dir() && state.canonicalize()? == state,
                "元数据路径异常"
            ),
        }
        let index = state.join("index.sqlite3");
        ensure!(
            fs::symlink_metadata(&index)?.is_file() && index.canonicalize()? == index,
            "索引路径异常"
        );
        Ok(Some(Catalog::read_only(&state)?))
    }

    /// Validate the saved device membership before serving or opening files.
    /// Never initialize an empty repository as a side effect of restoring one.
    pub fn repository_pairing(&self) -> Result<Option<String>> {
        self.checked_pairing(&Catalog::open(&self.receiver.state)?)
    }

    fn checked_pairing(&self, catalog: &Catalog) -> Result<Option<String>> {
        let Some(peer) = catalog.source()? else {
            return Ok(None);
        };
        ensure!(peer.is_repository(), "不支持旧版发布式仓库，请选择新目录");
        let device = Catalog::open(&self.receiver.identity_state)?;
        device.repository_key(peer, None)?;
        let replica = catalog.replica(peer)?.context("缺少仓库成员凭证")?;
        ensure!(replica.stamp.is_none(), "不支持发布端签名的基础索引");
        replica.ticket.verify(
            peer.id,
            peer.share.context("缺少仓库 ID")?,
            device.identity()?.public(),
        )?;
        Ok(Some(peer.to_string()))
    }

    /// Join using any current member's invitation. Never overwrite another
    /// repository already bound to this directory.
    pub async fn join_repository(&self, invitation: &str) -> Result<String> {
        let code = crate::share_code::repository(invitation)?;
        if let Some(current) = self.repository_pairing()? {
            ensure!(current == code.peer.to_string(), "此目录已加入其他仓库");
        } else {
            self.receiver
                .join_with_hints(code.peer, code.hints, code.credential)
                .await?;
        }
        Ok(code.peer.to_string())
    }

    /// Initialize the same replica used by every subsequent member. Reopening
    /// a previously stopped repository keeps its ID and signed changes.
    pub async fn create_repository(&self) -> Result<String> {
        let pairing = {
            let _guard = self.lock().await?;
            if let Some(pairing) = self.repository_pairing()? {
                return Ok(pairing);
            }
            let key = iroh::SecretKey::generate();
            let repository = crate::network::Peer::repository(key.public());
            self.receiver
                .install_repository(repository, key, None)
                .await?;
            repository.to_string()
        };
        self.sync(&pairing, self.backup_deleted()?, false).await?;
        Ok(pairing)
    }

    /// Create or join. A missing catalog is permitted only on this path.
    pub async fn open_async(device: &Receiver, directory: &Path) -> Result<Self> {
        let device = device.clone();
        let dir = directory.to_owned();
        tokio::task::spawn_blocking(move || Self::open(&device, &dir))
            .await
            .context("仓库打开任务中断")?
    }

    /// Reopen a saved member. Validate the ticket before running any recovery.
    pub async fn restore_async(
        device: &Receiver,
        directory: &Path,
        expected: Option<&str>,
    ) -> Result<Self> {
        let device = device.clone();
        let directory = directory.to_owned();
        let expected = expected.map(str::to_owned);
        tokio::task::spawn_blocking(move || {
            let catalog =
                Self::saved_catalog(&directory)?.context("缺少仓库记录，请检查失效登记")?;
            let receiver = device.with_folder_state(directory.join(METADATA));
            let folder = Self::from_receiver(receiver, directory)?;
            let pairing = folder
                .checked_pairing(&catalog)?
                .context("缺少仓库成员记录")?;
            drop(catalog);
            ensure!(
                expected.as_ref().is_none_or(|p| p == &pairing),
                "本机仓库与设置不匹配"
            );
            folder.recover_open()?;
            ensure!(
                folder.directory.canonicalize()? == folder.directory
                    && folder
                        .checked_pairing(
                            &Self::saved_catalog(&folder.directory)?.context("仓库记录已移除")?
                        )?
                        .as_ref()
                        == Some(&pairing),
                "仓库在打开时已变化"
            );
            folder.enable_file_history()?;
            Ok(folder)
        })
        .await
        .context("仓库恢复任务中断")?
    }

    pub fn open(device: &Receiver, directory: &Path) -> Result<Self> {
        let directory = directory.canonicalize()?;
        ensure!(
            !device.identity_state.starts_with(&directory),
            "应用数据目录不能位于同步文件夹内"
        );
        let receiver = device.in_folder(&directory)?;
        let folder = Self::from_receiver(receiver, directory)?;
        folder.recover_open()?;
        Ok(folder)
    }

    fn from_receiver(receiver: Receiver, directory: PathBuf) -> Result<Self> {
        ensure!(
            !receiver.identity_state.starts_with(&directory),
            "应用数据目录不能位于同步文件夹内"
        );
        Ok(Self {
            directory,
            receiver,
            downloads: Default::default(),
            range_reads: Default::default(),
            local_index: Default::default(),
            #[cfg(feature = "media-library")]
            media_cache: Default::default(),
        })
    }

    fn recover_open(&self) -> Result<()> {
        let receiver = &self.receiver;
        let directory = &self.directory;
        crate::rename::recover_if_needed(&receiver.state, directory)?;
        if receiver.state.join("blocks.sqlite3").is_file() {
            let _guard = Catalog::lock_replication(&receiver.state)?;
            let cat = Catalog::open(&receiver.state)?;
            cat.split_packed_replacements()?;
            crate::blocks::online::recover(&receiver.state, &cat)?;
        }
        if receiver.state.join("index.sqlite3").is_file() {
            Catalog::open(&receiver.state)?.recover_staged();
        }
        Ok(())
    }

    #[cfg(windows)]
    pub fn explorer_bases(&self) -> Result<BTreeMap<String, String>> {
        Catalog::open(&self.receiver.state)?.explorer_bases()
    }

    #[cfg(windows)]
    pub fn update_explorer_bases(&self, next: &BTreeMap<String, String>) -> Result<()> {
        Catalog::open(&self.receiver.state)?.update_explorer_bases(next)
    }

    /// Catalog listing without scanning the working tree.
    pub fn cloud_index(&self) -> Result<Option<IndexSnapshot>> {
        let mut index = self.receiver.index()?;
        if let Some(snapshot) = &mut index {
            let state = &self.receiver.state;
            let catalog = Catalog::open(state)?;
            let storage = catalog.load_storage()?;
            let manifest = catalog.resident_files()?;
            let packed = storage.kind == Some(StorageKind::Blocks);
            let stored = if packed {
                crate::blocks::cached_hashes(state)?
            } else {
                Default::default()
            };
            for file in &mut snapshot.files {
                file.pinned = storage.policy(&file.path) == Some(Availability::Pinned);
                file.local = manifest.get(&file.path) == Some(&file.content_hash)
                    && (!packed || stored.contains(&file.content_hash));
            }
        }
        Ok(index)
    }

    /// None selects the existing whole-file implementation for a local copy,
    /// a short file, or a peer which explicitly lacks range support.
    pub async fn cloud_range(
        &self,
        path: &str,
        hash: &str,
        offset: u64,
        len: usize,
    ) -> Result<Option<Vec<u8>>> {
        let _guard = self.range_reads.lock().await;
        let catalog = Catalog::open(&self.receiver.state)?;
        let (peer, entry) = catalog.lookup(path)?;
        ensure!(entry.hash == hash, "文件版本已变化");
        if !peer.is_repository()
            || !crate::network::parts::supported(&entry)
            || self.local_path(path).is_ok()
            || self.receiver.state.join("cache").join(hash).is_file()
        {
            return Ok(None);
        }
        if self.storage_kind()? == Some(StorageKind::Blocks)
            && !catalog.is_released(&entry)?
            && let Some(bytes) =
                crate::network::ranges::local_range(&self.receiver.state, &entry, offset, len)?
        {
            return Ok(Some(bytes));
        }
        let Some(replica) = catalog.download_sources(peer, &entry)?.0 else {
            return Ok(None);
        };
        let client = self.receiver.replica_client(peer, replica)?;
        let bytes = client.read_window(&entry, offset, len).await?;
        ensure!(
            catalog.lookup(path)?.1.hash == hash,
            "读取期间文件版本已变化"
        );
        Ok(bytes)
    }

    pub fn range_cache_size(&self) -> u64 {
        crate::network::ranges::cache_size(&self.receiver.state)
    }

    pub fn clear_range_cache(&self) -> Result<()> {
        let _guard = self
            .range_reads
            .try_lock()
            .context("文件读取中，请稍后再试")?;
        crate::network::ranges::empty(&self.receiver.state)
    }

    pub fn clear_cloud_range(&self, hash: &str) -> Result<()> {
        crate::network::ranges::forget(&self.receiver.state, hash)
    }

    /// Open a revision for the Explorer provider. The caller must verify the
    /// content hash before transfer, including for potentially edited files.
    pub async fn cloud_body(&self, path: &str, hash: &str) -> Result<File> {
        let mut catalog = Catalog::open(&self.receiver.state)?;
        let (peer, entry) = catalog.lookup(path)?;
        ensure!(entry.hash == hash, "文件版本已变化，请刷新后重试");
        let mut options = fs::OpenOptions::new();
        options.read(true);
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            // Do not let a writer modify the body between verification and transfer.
            options.share_mode(windows_sys::Win32::Storage::FileSystem::FILE_SHARE_READ);
        }
        if let Ok(local) = self.local_path(path)
            && let Ok(file) = options.open(local)
        {
            return Ok(file);
        }
        if let Some(file) = crate::catalog::local_body(
            &self.receiver.state,
            &entry,
            catalog.storage_config()?.kind,
        )? {
            return Ok(file);
        }
        let (temp, _) = self.receiver.fetch_body(&mut catalog, peer, &entry).await?;
        ensure!(
            catalog.lookup(path)?.1.hash == hash,
            "下载期间文件版本已变化"
        );
        Ok(temp.into_file())
    }

    pub fn forget_peer(&self, device: &str) -> Result<()> {
        let mut catalog = Catalog::open(&self.receiver.state)?;
        let (_, replica) = catalog.replica_owner()?.context("此目录未加入共享")?;
        let share = replica.ticket.share;
        let label = crate::presence::share_label(share);
        let local = self.receiver.device_id()?;
        ensure!(device != local, "不能移除本机");
        let transfers = self.receiver.transfer_status();
        let online = transfers
            .network
            .routes
            .iter()
            .any(|r| r.share == label && r.peer == device)
            || transfers
                .active
                .iter()
                .any(|t| t.folder_id == label && t.peer == device)
            || self
                .receiver
                .shared_connections()
                .borrow()
                .iter()
                .any(|edge| {
                    edge.share == label
                        && ((edge.first == local && edge.second == device)
                            || (edge.second == local && edge.first == device))
                });
        ensure!(!online, "设备仍在线，请在离线后移除");
        catalog.forget_peer(share, device)
    }

    pub fn index(&self) -> Result<Option<IndexSnapshot>> {
        self.index_with_local_directories(true)
    }

    /// UI refreshes on a monitored tree can use signed directory entries.
    /// Keep verifying availability for each indexed file in either mode.
    pub fn index_with_local_directories(&self, discover: bool) -> Result<Option<IndexSnapshot>> {
        let Some(mut index) = self.receiver.index()? else {
            return Ok(None);
        };
        let catalog = Catalog::open(&self.receiver.state)?;
        let materialized = catalog.resident_files()?;
        let root = Dir::open_ambient_dir(&self.directory, ambient_authority())?;
        let storage = catalog.load_storage()?;
        let packed = storage.kind == Some(StorageKind::Blocks);
        let stored = if packed {
            crate::blocks::cached_hashes(&self.receiver.state)?
        } else {
            Default::default()
        };
        if discover && !packed {
            index.directories.extend(directories(&root)?);
            index.directories.sort_unstable();
            index.directories.dedup();
        }
        let mut reports = catalog.reports(index.share_id.as_deref().unwrap_or(&index.peer))?;
        let local = self.receiver.device_id()?;
        reports.copies.remove(&local);
        reports.times.remove(&local);
        index.inventory_times = reports.times;
        for entry in &mut index.files {
            entry.local = materialized.get(&entry.path) == Some(&entry.content_hash)
                && root
                    .symlink_metadata(&entry.path)
                    .is_ok_and(|meta| meta.is_file() && !crate::catalog::needs_recall(&meta))
                && root
                    .canonicalize(&entry.path)
                    .is_ok_and(|relative| relative == Path::new(&entry.path));
            if packed {
                entry.local = stored.contains(&entry.content_hash)
                    && materialized.get(&entry.path) == Some(&entry.content_hash);
            }
            entry.pinned = storage.policy(&entry.path) == Some(Availability::Pinned);
            entry.expires_ms = entry.local.then(|| storage.expires(&entry.path)).flatten();
            entry.dimensions = if storage.options.metadata {
                catalog.dimensions(&entry.content_hash)?
            } else {
                None
            };
            entry.has_preview = storage.options.thumbnails
                && (entry.has_preview
                    || self
                        .receiver
                        .state
                        .join("offline-previews")
                        .join(format!("{}.jpg", entry.content_hash))
                        .is_file());
            entry.holders = reports
                .copies
                .iter()
                .filter(|(_, files)| files.get(&entry.path) == Some(&entry.content_hash))
                .map(|(peer, _)| peer.clone())
                .collect();
        }
        Ok(Some(index))
    }

    /// 通过已认证成员修复当前版本，可同时恢复共享相同块的历史和快照。
    pub async fn repair_blocks(&self) -> Result<crate::blocks::RepairReport> {
        let _sync = self.lock_sync().await?;
        crate::blocks::repair_remote(&self.receiver, &self.directory).await
    }

    pub fn storage_options(&self) -> Result<StorageOptions> {
        Ok(Catalog::open(&self.receiver.state)?
            .storage_config()?
            .options)
    }

    pub fn set_storage_options(&self, options: StorageOptions) -> Result<()> {
        storage::set_options(&self.receiver.state, options)
    }

    pub fn set_policy(&self, path: &str, policy: Availability) -> Result<()> {
        ensure!(
            policy != Availability::Online || self.sync_mode()? == SyncMode::Selective,
            "全量同步不能设为仅在线"
        );
        storage::set_policy(&self.receiver.state, path, policy)
    }

    pub fn keep_released_online(&self, paths: &[String]) -> Result<()> {
        ensure!(
            self.sync_mode()? == SyncMode::Selective,
            "全量同步不能设为仅在线"
        );
        if paths.is_empty() {
            return Ok(());
        }
        for path in paths {
            crate::catalog::validate_path(path)?;
        }
        Storage::update(&self.receiver.state, |saved| {
            for path in paths {
                saved.policies.insert(path.clone(), Availability::Online);
            }
        })
    }

    /// Persist one selection per transaction. A folder supersedes previous child overrides.
    pub fn pin_paths(&self, paths: Vec<String>) -> Result<()> {
        let paths: BTreeSet<_> = paths.into_iter().collect();
        ensure!(!paths.is_empty(), "未选择文件");
        for path in &paths {
            crate::catalog::validate_path(path)?;
        }
        let covers = |path: &str| {
            paths.contains(path)
                || path
                    .match_indices('/')
                    .any(|(i, _)| paths.contains(&path[..i]))
        };
        let index = self.index()?.context("仓库无索引")?;
        let mut present = BTreeSet::new();
        for file in &index.files {
            present.insert(file.path.as_str());
            for (i, _) in file.path.match_indices('/') {
                present.insert(&file.path[..i]);
            }
        }
        present.extend(index.directories.iter().map(String::as_str));
        ensure!(
            paths.iter().all(|p| present.contains(p.as_str())),
            "选中文件已变更，请刷新后重试"
        );
        Storage::update(&self.receiver.state, |storage| {
            storage.policies.retain(|path, _| !covers(path));
            let now = storage::now();
            for path in &paths {
                if path
                    .match_indices('/')
                    .any(|(i, _)| paths.contains(&path[..i]))
                {
                    continue;
                }
                storage.policies.insert(path.clone(), Availability::Pinned);
                storage.accessed.insert(path.clone(), now);
            }
        })?;
        // The manual queue and periodic sync share Downloads::begin. A pin
        // must not pause background recovery if the UI queue never starts.
        Ok(())
    }

    // A plain download may have been started before a later pin request.
    pub fn keep_download(&self, path: &str) -> Result<()> {
        crate::catalog::validate_path(path)?;
        Storage::update(&self.receiver.state, |storage| {
            if storage.policy(path) != Some(Availability::Pinned) {
                storage.set_policy(path, Availability::Offline);
            } else {
                storage.accessed.insert(path.to_string(), storage::now());
            }
        })
    }

    pub fn touch(&self, path: &str) -> Result<()> {
        Storage::touch(&self.receiver.state, path)
    }

    pub fn offline_preview(&self, path: &str) -> Result<Vec<u8>> {
        ensure!(self.storage_options()?.thumbnails, "未开启缩略图缓存。");
        Ok(self.preview(path)?.jpeg)
    }

    async fn report_inventory(
        &self,
        peer: crate::network::Peer,
        entries: &[FileEntry],
    ) -> Result<()> {
        if peer.share.is_none() {
            return Ok(());
        }
        let catalog = Catalog::open(&self.receiver.state)?;
        let Some(replica) = catalog.replica(peer)? else {
            return Ok(());
        };
        // 对等仓库只查询各节点自行签发的清单，无需构造发布者专用的本地完整报告。
        if peer.is_repository() {
            let hosts = self.receiver.received_hosts(&catalog, peer)?;
            let share = crate::presence::share_label(replica.ticket.share);
            let reports = self
                .receiver
                .replica_client(peer, replica)?
                .inventory(&hosts, &[])
                .await?;
            return catalog.save_reports(&share, &reports);
        }
        let materialized = catalog.resident_files()?;
        let root = Dir::open_ambient_dir(&self.directory, ambient_authority())?;
        let stored = if self.storage_kind()? == Some(StorageKind::Blocks) {
            crate::blocks::cached_hashes(&self.receiver.state)?
        } else {
            Default::default()
        };
        let mut available = Vec::new();
        for entry in entries {
            let cached = self.receiver.state.join("cache").join(&entry.hash);
            if !catalog.is_released(entry)?
                && (stored.contains(&entry.hash)
                    || cached
                        .metadata()
                        .is_ok_and(|meta| meta.is_file() && meta.len() == entry.size)
                    || (materialized.get(&entry.path) == Some(&entry.hash)
                        && root.symlink_metadata(&entry.path).is_ok_and(|meta| {
                            meta.is_file()
                                && !crate::catalog::needs_recall(&meta)
                                && meta.len() == entry.size
                        })))
            {
                available.push(entry.clone());
            }
        }
        let hosts = self.receiver.received_hosts(&catalog, peer)?;
        let share = crate::presence::share_label(replica.ticket.share);
        let reports = self
            .receiver
            .replica_client(peer, replica)?
            .inventory(&hosts, &available)
            .await?;
        catalog.save_reports(&share, &reports)
    }

    pub fn sync_mode(&self) -> Result<SyncMode> {
        Catalog::open(&self.receiver.state)?.sync_mode()
    }

    pub fn set_sync_mode(&self, mode: SyncMode) -> Result<()> {
        let _guard = Catalog::try_lock_replication(&self.receiver.state)
            .context("仓库正在应用更改，请稍后切换同步模式")?;
        Catalog::open(&self.receiver.state)?.set_sync_mode(mode)
    }

    pub async fn share_code(&self, kind: crate::ShareCodeKind) -> Result<String> {
        self.receiver.member_share_code(kind).await
    }

    pub fn backup_deleted(&self) -> Result<bool> {
        Catalog::open(&self.receiver.state)?.backup_deleted()
    }

    pub fn set_backup_deleted(&self, enabled: bool) -> Result<()> {
        Catalog::open(&self.receiver.state)?.set_backup_deleted(enabled)
    }

    pub fn serve(&self) -> ReplicaRegistration {
        self.receiver.serve_folder()
    }

    pub fn preview(&self, path: &str) -> Result<crate::Preview> {
        if self.storage_options()?.thumbnails {
            let (_, entry) = Catalog::open(&self.receiver.state)?.lookup(path)?;
            let cached = crate::thumbnail::offline_path(&self.receiver.state, &entry);
            if let Ok(jpeg) = fs::read(&cached) {
                return Ok(crate::Preview { path: cached, jpeg });
            }
        }
        self.receiver.preview(path)
    }

    /// Open only a resident copy, without fetching a peer or exposing a mount.
    pub fn open_download(&self, path: &str) -> Result<File> {
        let state = &self.receiver.state;
        let catalog = Catalog::open(state)?;
        if catalog.storage_config()?.kind != Some(StorageKind::Blocks) {
            return Ok(File::open(self.local_path(path)?)?);
        }
        let (_, entry) = catalog.lookup(path)?;
        ensure!(
            catalog.resident_files()?.get(path) == Some(&entry.hash),
            "文件尚未下载，请刷新后重试"
        );
        Ok(crate::blocks::cached(state, &entry)?
            .context("本地分块不可用，请检查仓库完整性")?
            .into_file())
    }

    pub fn local_path(&self, path: &str) -> Result<PathBuf> {
        let catalog = Catalog::open(&self.receiver.state)?;
        let (_, entry) = catalog.lookup(path)?;
        ensure!(
            catalog.materialized_hash(path)?.as_ref() == Some(&entry.hash),
            "the local file is not up to date"
        );
        let root = Dir::open_ambient_dir(&self.directory, ambient_authority())?;
        let relative = root.canonicalize(&entry.path)?;
        ensure!(
            relative == Path::new(&entry.path)
                && root
                    .symlink_metadata(&relative)
                    .is_ok_and(|m| m.is_file() && !crate::catalog::needs_recall(&m)),
            "the local file is not available"
        );
        Ok(self.directory.join(relative))
    }

    async fn lock(&self) -> Result<CatalogLock> {
        let state = self.receiver.state.clone();
        tokio::task::spawn_blocking(move || Catalog::lock_replication(&state)).await?
    }

    async fn lock_sync(&self) -> Result<CatalogLock> {
        // Android's process-local lock must not block a Tokio worker.
        let state = self.receiver.state.clone();
        tokio::task::spawn_blocking(move || Catalog::lock_sync(&state)).await?
    }

    pub async fn release(&self, path: &str) -> Result<u64> {
        self.release_copy(path, false).await
    }

    async fn release_copy(&self, path: &str, automatic: bool) -> Result<u64> {
        ensure!(self.pending_storage()?.is_none(), "请先在设置中继续重建");
        let _guard = self.lock().await?;
        let mut catalog = Catalog::open(&self.receiver.state)?;
        let (peer, entry) = catalog.lookup(path)?;
        ensure!(
            catalog.sync_mode()? == SyncMode::Selective,
            "全量同步不能释放本机副本"
        );
        if automatic && !catalog.load_storage()?.should_release(path) {
            return Ok(0);
        }
        ensure!(
            peer.is_repository() || !catalog.member_view()?.pending.contains_key(path),
            "文件变更尚未确认，暂不能释放本机副本"
        );
        let root = Dir::open_ambient_dir(&self.directory, ambient_authority())?;
        let file = hash_file(&root, path)?;
        // A user may have put the same bytes back since the last release.
        // Only a genuinely absent working copy makes a retry a no-op.
        if file.is_none() && catalog.is_released(&entry)? {
            return Ok(0);
        }
        ensure!(
            !catalog.is_held(&entry.hash)?,
            "这是另一台设备保留的可恢复副本，请先在那台设备下载原文件。"
        );
        ensure!(
            file.as_ref().is_none_or(|hash| hash == &entry.hash),
            "本机文件有尚未同步的修改"
        );
        if peer.is_repository() {
            let replica = catalog.replica(peer)?.context("missing membership")?;
            self.receiver
                .replica_client(peer, replica)?
                .verify_other_copy(&entry)
                .await?;
            ensure!(
                catalog.lookup(path)?.1.hash == entry.hash && hash_file(&root, path)? == file,
                "检查远端副本期间文件已变更"
            );
        }
        self.index_local(std::slice::from_ref(&entry)).await?;
        if file.is_some() {
            external::before_release(&catalog, path)?;
        }
        crate::blocks::online::prepare(
            &self.receiver.state,
            &catalog,
            std::slice::from_ref(&entry),
        )?;
        let cached =
            catalog.release_checked(path, &self.receiver.state, true, |latest, storage| {
                ensure!(latest.hash == entry.hash, "释放期间文件版本发生变化");
                ensure!(
                    !automatic || storage.should_release(path),
                    "保留策略或访问时间已更新，跳过自动释放"
                );
                if file.is_some() {
                    remove_verified(&root, &self.receiver.state, path, &entry.hash)?;
                }
                Ok(())
            })?;
        if peer.is_repository() {
            crate::blocks::online::recover(&self.receiver.state, &catalog)?;
        } else {
            crate::blocks::forget(&self.receiver.state, path, None)?;
        }
        Ok(cached.saturating_add(file.map_or(0, |_| entry.size)))
    }

    pub fn defer_download(&self, path: &str) {
        self.downloads.defer(path);
    }

    pub fn cancel_download(&self, path: &str, queued: bool) -> bool {
        self.downloads.cancel(path, queued)
    }

    pub async fn download(&self, path: &str) -> Result<u64> {
        self.download_for_user(path, false).await
    }

    /// Complete a plain download and its local policy update under the same
    /// replication lock. Inherited downloads never rewrite a folder policy.
    pub async fn download_for_user(&self, path: &str, keep: bool) -> Result<u64> {
        self.download_revision(path, keep, None).await
    }

    // A caller fetching a bounded resource authorizes only the inspected entry.
    // Do not follow a stale response to a different (possibly much larger) file.
    async fn download_revision(
        &self,
        path: &str,
        keep: bool,
        expected: Option<(crate::network::Peer, &FileEntry, &str)>,
    ) -> Result<u64> {
        ensure!(self.pending_storage()?.is_none(), "请先在设置中继续重建");
        let job = self.downloads.begin(path, true).context("此文件正在下载")?;
        let ((cached, received), _guard) = job
            .fetch(async {
                let body = if let Some((peer, entry, _)) = expected {
                    let mut catalog = Catalog::open(&self.receiver.state)?;
                    self.receiver.get_once(&mut catalog, peer, entry).await?
                } else {
                    self.receiver.get_with_stats(path).await?
                };
                Ok((body, self.lock().await?))
            })
            .await?
            .context("下载已停止")?;
        ensure!(self.pending_storage()?.is_none(), "请先在设置中继续重建");
        let catalog = Catalog::open(&self.receiver.state)?;
        let (peer, entry) = catalog.lookup(path)?;
        if let Some((origin, selected, version)) = expected {
            ensure!(
                peer == origin
                    && entry.size == selected.size
                    && entry.hash == selected.hash
                    && catalog
                        .signed_file(path)?
                        .is_some_and(|(tag, _)| tag == version),
                "下载期间索引发生变化，请重试"
            );
        }
        ensure!(
            cached.file_name().and_then(|name| name.to_str()) == Some(entry.hash.as_str()),
            "file changed while downloading; rescan the folder"
        );
        let root = Dir::open_ambient_dir(&self.directory, ambient_authority())?;
        let previous = catalog.materialized_hash(path)?;
        let previous = previous.as_ref();
        let local = hash_file(&root, path)?;
        if local.as_ref() != Some(&entry.hash) {
            if expected.is_some() {
                // install_file verifies a cloud placeholder under an exclusive
                // handle. Do not open it here or displace an uncommitted edit.
                let safe = match root.symlink_metadata(path) {
                    Err(e) if e.kind() == io::ErrorKind::NotFound => true,
                    Err(e) => return Err(e.into()),
                    Ok(meta) => {
                        crate::catalog::needs_recall(&meta)
                            || (meta.is_file() && local.is_some() && local.as_ref() == previous)
                    }
                };
                ensure!(safe, "本机文件有未同步的修改");
            }
            self.install_file(&root, &entry, &cached, previous)?;
        } else {
            apply_existing_times(&root, &entry)?;
            self.finish_plain_download(&entry)?;
        }
        catalog.mark_materialized(&entry)?;
        let packed = catalog.storage_config()?.kind == Some(StorageKind::Blocks);
        external::remember_download(&catalog, &root, &entry)?;
        if keep {
            self.keep_download(path)?;
        } else {
            self.touch(path)?;
        }
        drop(_guard);
        if packed {
            Catalog::collect_in_background(&self.receiver.state, None).await?;
        }
        self.index_local(std::slice::from_ref(&entry)).await?;
        Ok(received)
    }

    fn install_file(
        &self,
        root: &Dir,
        entry: &FileEntry,
        cached: &Path,
        previous: Option<&String>,
    ) -> Result<()> {
        if self.track_download(entry, cached)? {
            return Ok(());
        }
        let path = entry.path.as_str();
        let target = Path::new(path);
        if let Some(parent) = target.parent().filter(|path| !path.as_os_str().is_empty()) {
            ensure_parents(root, &self.directory, parent)?;
        }
        let (mut temp, slot) = temporary_slot(root, &self.directory, "staging")?;
        // Two paths can finish a download of the same hash before either
        // acquires the install lock. The first install retires the shared cache.
        let source = match File::open(cached) {
            Ok(file) => file,
            Err(error)
                if error.kind() == io::ErrorKind::NotFound
                    && self.storage_kind()? == Some(StorageKind::Files) =>
            {
                Catalog::open(&self.receiver.state)?
                    .matching_working_body(entry)?
                    .ok_or(error)?
            }
            Err(error) => return Err(error.into()),
        };
        crate::blocks::copy_checked(source, temp.as_file_mut(), &entry.hash, entry.size)?;
        apply_times(temp.as_file(), entry)?;
        temp.as_file_mut().sync_all()?;
        let meta = match root.symlink_metadata(target) {
            Ok(m) => Some(m),
            Err(e) if e.kind() == io::ErrorKind::NotFound => None,
            Err(e) => return Err(e.into()),
        };
        #[cfg(windows)]
        if meta.as_ref().is_some_and(crate::catalog::needs_recall) {
            // A partial body is neither an ordinary conflict nor a missing
            // file. Never replace an unverified or locally modified placeholder.
            ensure!(root.canonicalize(target)? == target, "文件路径已改变");
            cloud_install::retire(&self.directory.join(target), path)?;
            temp.persist_noclobber(self.directory.join(target))?;
            return self.finish_plain_download(entry);
        }
        if let Some(meta) = meta
            && (!meta.is_file() || hash_file(root, path)?.as_ref() != previous)
        {
            archive(root, &self.directory, path, "conflicts")?;
        }
        root.rename(slot, root, target)?;
        drop(temp);
        self.finish_plain_download(entry)?;
        crate::blocks::capture(
            &self.receiver.state,
            root,
            std::iter::once(entry),
            self.storage_options()?,
        )?;
        Ok(())
    }

    fn finish_plain_download(&self, entry: &FileEntry) -> Result<()> {
        if self.storage_kind()? == Some(StorageKind::Files) {
            self.track_local(std::slice::from_ref(entry))?;
        }
        Ok(())
    }

    async fn scan_local(&self, root: &Dir, force: bool) -> Result<(Vec<FileEntry>, bool)> {
        let cache = self.local_index.clone();
        let root = root.try_clone()?;
        let state = self.receiver.state.clone();
        tokio::task::spawn_blocking(move || {
            let _scan = crate::index_task::Task::new(&state, "检查本地文件", 0);
            let mut indexed = cache.lock().unwrap();
            let (found, complete) =
                crate::catalog::scan_working_tree(&root, Some(&indexed), force)?;
            *indexed = found;
            Ok((indexed.values().cloned().collect(), complete))
        })
        .await?
    }

    async fn publish_edits(
        &self,
        edits: BTreeMap<String, Option<FileEntry>>,
    ) -> Result<Vec<FileEntry>> {
        let _sync = self.lock_sync().await?;
        publish_locked(&self.receiver, edits, None)
    }

    async fn upload_changes(
        &self,
        peer: crate::network::Peer,
        entries: &mut Vec<FileEntry>,
        force: bool,
        contributions: &mut Vec<FileEntry>,
        backup: bool,
    ) -> Result<bool> {
        if peer.share.is_none() {
            return Ok(false);
        }
        let _locks = if peer.is_repository() {
            Some((self.lock().await?, self.lock_sync().await?))
        } else {
            None
        };
        let mut catalog = Catalog::open(&self.receiver.state)?;
        let Some(replica) = catalog.replica(peer)? else {
            return Ok(false);
        };
        if peer.is_repository() {
            *entries = catalog.replica_index(replica.ticket.share)?.1;
        }
        let client = self.receiver.replica_client(peer, replica)?;
        let hosts = self.receiver.received_hosts(&catalog, peer)?;
        let versions: BTreeMap<_, _> = entries
            .iter()
            .map(|entry| (entry.path.as_str(), entry.hash.as_str()))
            .collect();
        let manifest = catalog.materialized_files()?;
        let root = Dir::open_ambient_dir(&self.directory, ambient_authority())?;
        let state = self.receiver.state.clone();
        self.seed_history(entries, &manifest, &root)?;
        let storage = catalog.load_storage()?;
        let plain = storage.kind == Some(StorageKind::Files);
        let (local, complete) = self.scan_local(&root, force).await?;
        let mut uploaded = false;
        let mut view = catalog.member_view()?;
        let mut edits = BTreeMap::new();
        let local_edits = peer.is_repository() || view.offline;
        if !local_edits {
            // Publish replacements before tombstones (including both halves of renames).
            let mut complete = true;
            for change in view.pending.values() {
                let Some(entry) = &change.file else { continue };
                if let Some(file) = crate::catalog::local_body(&state, entry, storage.kind)?
                    && client
                        .upload(&hosts, entry, change.base.as_deref(), file)
                        .await?
                {
                    uploaded = true;
                } else {
                    complete = false;
                }
            }
            if complete {
                for change in view.pending.values().filter(|c| c.file.is_none()) {
                    if let Some(hash) = &change.base {
                        let digest = deletion_digest(
                            &change.path,
                            &BTreeMap::from([(change.path.clone(), hash.clone())]),
                        )?;
                        client.delete(&hosts, &change.path, digest).await?;
                        uploaded = true;
                    }
                }
            }
        }
        #[cfg(windows)]
        let projected = catalog.explorer_bases()?;
        for entry in local {
            let current = versions.get(entry.path.as_str()).copied();
            let baseline = manifest.get(&entry.path).map(String::as_str);
            // An editor can atomically replace a placeholder before the first
            // complete download has been observed by a regular folder scan.
            #[cfg(windows)]
            let baseline = projected.get(&entry.path).map(String::as_str).or(baseline);
            if current == Some(&entry.hash)
                && (manifest.get(&entry.path) != Some(&entry.hash)
                    || catalog.is_released(&entry)?)
            {
                // A local addition can already exist remotely after a lost upload reply.
                contributions.push(entry);
                continue;
            }
            if current == Some(&entry.hash) || current != baseline {
                continue;
            }
            let mut file = root.open(&entry.path)?.into_std();
            if plain && peer.is_repository() {
                edits.insert(entry.path.clone(), Some(entry.clone()));
                contributions.push(entry);
                continue;
            }
            // Capture the submitted version so the node can serve it as a replica immediately.
            let cache = state.join("cache");
            fs::create_dir_all(&cache)?;
            let mut staged = NamedTempFile::new_in(&cache)?;
            io::copy(&mut file, staged.as_file_mut())?;
            use std::io::Seek;
            staged.as_file_mut().rewind()?;
            if local_edits {
                let mut hash = blake3::Hasher::new();
                hash.update_reader(staged.as_file_mut())?;
                ensure!(
                    hash.finalize().to_hex().as_str() == entry.hash,
                    "local file changed during scan"
                );
                staged.persist(cache.join(&entry.hash))?;
                edits.insert(entry.path.clone(), Some(entry.clone()));
                contributions.push(entry);
                continue;
            }
            match client
                .upload(&hosts, &entry, baseline, staged.reopen()?)
                .await
            {
                Ok(true) => {
                    staged.persist(cache.join(&entry.hash))?;
                    contributions.push(entry);
                    uploaded = true;
                }
                Ok(false) => {}
                Err(error) => eprintln!("Upload {}: {error:#}", entry.path),
            }
        }
        if peer.is_repository() {
            let dirs = directories(&root)?.into_iter().collect();
            let plan =
                external::Plan::prepare(self, &catalog, &view, &root, &dirs, &mut edits, complete)?;

            for path in &plan.removed {
                view.pending.remove(path);
            }
            let new_dirs = directories_sync::new_directories(&catalog, &view, &dirs)?;
            if !edits.is_empty() || !new_dirs.is_empty() {
                if plain {
                    Box::pin(plan.preserve_plain(self, entries, &edits, backup)).await?;
                    // Fetching old revisions can take time. Revalidate edits
                    // before signing a body that is served from the live path.
                    for entry in edits.values().flatten() {
                        ensure!(
                            hash_file(&root, &entry.path)?.as_ref() == Some(&entry.hash),
                            "同步期间文件已变化，请重试"
                        );
                    }
                } else if backup {
                    plan.backup(self, &catalog, &root)?;
                }
                plan.verify(&root)?;
                plan.apply_local_removals(&mut catalog, &root, &state)?;
                *entries =
                    publish_changes_locked(&self.receiver, edits, &new_dirs, None, &plan.moves)?;
                if !plan.moves.is_empty() {
                    crate::rename::recover(&catalog, &state, &self.directory)?;
                }
            } else {
                plan.apply_local_removals(&mut catalog, &root, &state)?;
            }
        } else if !edits.is_empty() {
            *entries = self.publish_edits(edits).await?;
        }
        let saved = catalog.load_storage()?;
        if saved.kind.is_none() && saved.options.block_store {
            let index = self.local_index.clone();
            tokio::task::spawn_blocking(move || {
                crate::blocks::capture_tree(&state, &root, &index.lock().unwrap(), saved.options)
            })
            .await??;
        }
        Ok(uploaded)
    }

    pub async fn delete_everywhere(
        &self,
        path: &str,
        expected: &BTreeMap<String, String>,
    ) -> Result<()> {
        ensure!(self.pending_storage()?.is_none(), "请先在设置中继续重建");
        if expected.is_empty() && self.repository_pairing()?.is_some() {
            let revision = Catalog::open(&self.receiver.state)?
                .member_view()?
                .delete_revision();
            return self.delete_selection(&BTreeSet::from([path.to_owned()]), expected, &revision);
        }
        let digest = deletion_digest(path, expected)?;
        let catalog = Catalog::open(&self.receiver.state)?;
        let (peer, replica) = catalog.replica_owner()?.context("没有可用的发布端")?;
        if !peer.is_repository() && !catalog.member_view()?.offline {
            self.join_directory(&peer.to_string()).await?;
        }
        if peer.is_repository() || catalog.member_view()?.offline {
            let _guard = self.lock().await?;
            let prefix = format!("{path}/");
            let current: BTreeMap<_, _> = catalog
                .replica_index(replica.ticket.share)?
                .1
                .into_iter()
                .filter(|e| e.path == path || e.path.starts_with(&prefix))
                .map(|e| (e.path, e.hash))
                .collect();
            ensure!(current == *expected, "文件列表已变更，请刷新后重新确认");
            self.publish_edits(current.into_keys().map(|p| (p, None)).collect())
                .await?;
        } else {
            let hosts = self.receiver.received_hosts(&catalog, peer)?;
            self.receiver
                .replica_client(peer, replica)?
                .delete(&hosts, path, digest)
                .await?;
            // Only apply removals after verifying the publisher's new signed directory.
            self.join_directory(&peer.to_string())
                .await
                .context("删除请求已提交，等待下次同步更新本机")?;
        }
        let index = self.index()?.context("没有可用的索引")?;
        let remaining: BTreeSet<_> = index.files.iter().map(|f| f.path.as_str()).collect();
        let root = Dir::open_ambient_dir(&self.directory, ambient_authority())?;
        let _guard = self.lock().await?;
        for (file, previous) in catalog.materialized_files()? {
            if expected.contains_key(&file) && !remaining.contains(file.as_str()) {
                self.remove_deleted(&root, &catalog, &file, &previous, self.backup_deleted()?)?;
            }
        }
        Ok(())
    }

    fn remove_deleted(
        &self,
        root: &Dir,
        catalog: &Catalog,
        path: &str,
        previous: &str,
        backup: bool,
    ) -> Result<()> {
        crate::catalog::validate_path(path)?;
        if let Some(local) = hash_file(root, path)? {
            if local != previous {
                archive(root, &self.directory, path, "conflicts")?;
            } else {
                if self.storage_kind()? == Some(StorageKind::Files) {
                    crate::blocks::preserve_before_replace(&self.receiver.state, path, None)?;
                }
                remove_copy(root, &self.receiver.state, path, previous, backup)?;
            }
        }
        if backup
            && self.storage_kind()? == Some(StorageKind::Blocks)
            && catalog.resident_files()?.contains_key(path)
        {
            crate::snapshots::packed_snapshot(&self.receiver.state, Some((path, previous)))?;
        }
        catalog.set_hold(path, previous, false)?;
        let options = self.storage_options()?;
        // Retire a previously captured head even while recording is disabled.
        // In that case preserve every saved version without applying new limits.
        let limit = if options.block_store || self.storage_kind()?.is_some() {
            options.history_limit
        } else {
            u32::MAX
        };
        crate::blocks::forget(&self.receiver.state, path, Some(limit))?;
        catalog.forget_materialized(path)?;
        Ok(())
    }

    pub async fn rename(&self, path: &str, destination: &str) -> Result<()> {
        ensure!(self.pending_storage()?.is_none(), "请先在设置中继续重建");
        crate::catalog::validate_path(path)?;
        crate::catalog::validate_path(destination)?;
        ensure!(
            Path::new(path).parent() == Path::new(destination).parent(),
            "rename must stay in the same folder"
        );
        let mut catalog = Catalog::open(&self.receiver.state)?;
        let (peer, replica) = catalog
            .replica_owner()?
            .context("no active shared folder")?;
        if !peer.is_repository() && !catalog.member_view()?.offline {
            self.join_directory(&peer.to_string()).await?;
        }
        if peer.is_repository() || catalog.member_view()?.offline {
            let receiver = self.receiver.clone();
            let directory = self.directory.clone();
            let source = path.to_owned();
            let destination = destination.to_owned();
            return tokio::task::spawn_blocking(move || {
                crate::rename::execute(&receiver, &directory, &source, &destination)
            })
            .await?;
        }
        let _guard = self.lock().await?;
        let root = Dir::open_ambient_dir(&self.directory, ambient_authority())?;
        {
            let hosts = self.receiver.received_hosts(&catalog, peer)?;
            self.receiver
                .replica_client(peer, replica)?
                .rename(&hosts, path, destination)
                .await?;
        }
        if root.symlink_metadata(path).is_ok()
            && root
                .symlink_metadata(destination)
                .is_err_and(|err| err.kind() == io::ErrorKind::NotFound)
        {
            crate::rename::move_new(&root, &self.directory, path, destination)?;
            catalog.rename_materialized(path, destination)?;
            crate::blocks::rename(&self.receiver.state, path, destination)?;
        }
        Ok(())
    }

    /// Join and publish the verified list immediately. The scheduler handles bodies and images.
    pub async fn join_directory(&self, pairing: &str) -> Result<()> {
        self.receiver
            .read_directory(pairing, None, false, true)
            .await?;
        Ok(())
    }

    /// Refresh the signed file list and enabled image details without materializing files.
    pub async fn sync_index_only(&self, pairing: &str) -> Result<()> {
        ensure!(self.pending_storage()?.is_none(), "请先在设置中继续重建");
        self.index_resident().await?;
        let (_, entries, peers) = self.receiver.sync_connection(pairing, None, false).await?;
        if peers.attempted > 0 && peers.succeeded == 0 {
            anyhow::bail!("无法更新索引，对端均未响应");
        }
        {
            let _guard = self.lock().await?;
            Catalog::open(&self.receiver.state)?.split_packed_replacements()?;
        }
        self.index_local(&entries).await
    }

    async fn merge_repository(
        &self,
        pairing: &str,
        force: bool,
        local: &[FileEntry],
        deferred: &mut Option<anyhow::Error>,
    ) -> Result<(Vec<FileEntry>, crate::PeerSync)> {
        let error = match self
            .receiver
            .read_directory(pairing, None, force, false)
            .await
        {
            Ok((_, index)) => {
                if index.collisions.is_empty() {
                    return Ok((index.entries, index.peers));
                }
                // The poll released its sync lock. Recheck the exact local
                // revision under both rename locks before moving any bytes.
                let receiver = self.receiver.clone();
                let directory = self.directory.clone();
                let (changed, retry) = tokio::task::spawn_blocking(move || -> Result<_> {
                    let mut changed = false;
                    let mut retry = None;
                    for collision in index.collisions {
                        match crate::rename::resolve_file_collision(
                            &receiver, &directory, &collision,
                        ) {
                            Ok(moved) => changed |= moved,
                            Err(error) => {
                                // A locked file can wait for another scan. Never
                                // proceed past a move still requiring recovery.
                                if Catalog::open(&receiver.state)?.pending_rename()?.is_some() {
                                    return Err(error);
                                }
                                retry.get_or_insert_with(|| {
                                    error.context(format!(
                                        "「{}」文件与目录冲突，已保留原件，将重试改名",
                                        collision.path
                                    ))
                                });
                            }
                        }
                    }
                    Ok((changed, retry))
                })
                .await??;
                *deferred = retry;
                if !changed {
                    return Ok((index.entries, index.peers));
                }
                // Re-poll once to receive the children deferred by the first merge.
                let (_, entries, peers) =
                    self.receiver.sync_connection(pairing, None, force).await?;
                return Ok((entries, peers));
            }
            Err(error) => error,
        };
        let Some(conflicts) = error.downcast_ref::<crate::catalog::CaseConflicts>() else {
            return Err(error);
        };
        // The failed merge rolled back. Only move a file we already own,
        // using the normal verified, no-clobber rename and its recovery log.
        // A monitored idle refresh has no scan input. Read the old index only
        // on the exceptional collision path, after the failed merge rolled back.
        let fallback;
        let local = if local.is_empty() {
            let cat = Catalog::open(&self.receiver.state)?;
            let (_, replica) = cat.replica_owner()?.context("未连接仓库")?;
            fallback = cat.replica_index(replica.ticket.share)?.1;
            &fallback
        } else {
            local
        };
        let paths: BTreeSet<_> = local.iter().map(|entry| entry.path.as_str()).collect();
        for pair in &conflicts.0 {
            let Some(source) = pair.iter().find(|p| paths.contains(p.as_str())) else {
                return Err(error);
            };
            let target = crate::rename::case_destination(source);
            Box::pin(self.rename(source, &target))
                .await
                .with_context(|| format!("无法保留大小写冲突副本「{target}」"))?;
        }
        // One retry only. A new collision must go through a fresh local scan.
        let (_, entries, peers) = self.receiver.sync_connection(pairing, None, force).await?;
        Ok((entries, peers))
    }

    pub async fn sync(
        &self,
        pairing: &str,
        backup_deleted: bool,
        force: bool,
    ) -> Result<FolderSyncReport> {
        self.sync_with_local_scan(pairing, backup_deleted, force, true)
            .await
    }

    /// Only a monitored, already joined RS3 working tree may skip discovery.
    /// Always merge peer changes and apply download and retention policies.
    pub async fn sync_with_local_scan(
        &self,
        pairing: &str,
        backup_deleted: bool,
        force: bool,
        scan: bool,
    ) -> Result<FolderSyncReport> {
        crate::rename::recover_if_needed(&self.receiver.state, &self.directory)?;
        ensure!(
            self.pending_storage()?.is_none(),
            "上次存储重建未完成，请到仓库设置继续重建"
        );
        let mode = self.sync_mode()?;
        // Sign outstanding local writes against the last observed clocks
        // before pulling remote edits, so concurrent changes remain concurrent.
        let mut catalog = Catalog::open(&self.receiver.state)?;
        let local = catalog.replica_owner()?.filter(|(peer, _)| {
            peer.is_repository()
                && self
                    .receiver
                    .folder_id(pairing)
                    .is_ok_and(|id| id == peer.folder_id())
        });
        let scan_first = local.is_some();
        let discover = force || scan || !scan_first;
        let (peer, mut entries, mut peers) = match local {
            // upload_changes refreshes the index under the replication lock.
            Some((peer, _)) => (peer, Vec::new(), crate::PeerSync::default()),
            None => self.receiver.sync_connection(pairing, None, force).await?,
        };
        let mut contributions = Vec::new();
        let uploaded = discover
            && self
                .upload_changes(
                    peer,
                    &mut entries,
                    force,
                    &mut contributions,
                    backup_deleted,
                )
                .await?;
        let prior_serial = catalog.apply_serial()?;
        let mut conflict_error = None;
        if scan_first {
            catalog.accept_local_copies(&contributions)?;
            self.track_local(&contributions)?;
            (entries, peers) =
                Box::pin(self.merge_repository(pairing, force, &entries, &mut conflict_error))
                    .await?;
        } else if uploaded {
            (_, entries, peers) = self
                .receiver
                .sync_connection(&peer.to_string(), None, false)
                .await?;
        }
        let mut total_files = entries.len();
        let config = catalog.storage_config()?;
        let mut checkpoint = if scan_first
            && mode == SyncMode::Full
            && config.kind == Some(StorageKind::Blocks)
            && config.options.idle_days == 0
        {
            Some(catalog.begin_apply(!discover)?)
        } else {
            None
        };
        let subset = checkpoint.as_ref().and_then(|c| c.subset.as_ref());
        let incremental = subset.is_some();
        if let Some(paths) = subset {
            entries = catalog.queued_files(paths)?;
        } else if let Some(check) = &checkpoint
            && prior_serial != Some(check.serial)
        {
            entries = catalog
                .replica_index(peer.share.context("缺少仓库标识")?)?
                .1;
            total_files = entries.len();
        }
        let relative_paths: BTreeSet<_> = entries.iter().map(|entry| entry.path.as_str()).collect();
        if !scan_first {
            catalog.accept_local_copies(&contributions)?;
            self.track_local(&contributions)?;
        }
        let manifest = if let Some(paths) = subset {
            catalog.materialized_subset(paths)?
        } else {
            catalog.materialized_files()?
        };
        let root = Dir::open_ambient_dir(&self.directory, ambient_authority())?;
        let guard = self.lock().await?;
        catalog.split_packed_replacements()?;
        if peer.is_repository() && config.kind == Some(StorageKind::Files) {
            external::split_recreated(self, &catalog, &root, &entries)?;
        }
        if peer.is_repository()
            && manifest
                .keys()
                .any(|p| !relative_paths.contains(p.as_str()))
        {
            crate::blocks::online::follow_moves(&self.receiver.state, &catalog)?;
            external::follow_history(self, &catalog, &manifest)?;
            if config.kind == Some(StorageKind::Files) && config.rebuilding.is_none() {
                // 删除旧路径之前保留同内容新路径所需的正文，不合并两者的版本链。
                let removed: BTreeSet<_> = manifest
                    .iter()
                    .filter(|(path, _)| !relative_paths.contains(path.as_str()))
                    .map(|(_, hash)| hash)
                    .collect();
                let saved = catalog.load_storage()?;
                for entry in &entries {
                    if !removed.contains(&entry.hash)
                        || manifest.contains_key(&entry.path)
                        || (mode == SyncMode::Selective && saved.should_release(&entry.path))
                        || (mode == SyncMode::Selective
                            && saved.policy(&entry.path) != Some(Availability::Pinned))
                        || !root
                            .symlink_metadata(&entry.path)
                            .is_err_and(|e| e.kind() == io::ErrorKind::NotFound)
                    {
                        continue;
                    }
                    let cache = self.receiver.state.join("cache").join(&entry.hash);
                    if !crate::catalog::body_is_valid(&cache, entry)?
                        && let Some(staged) = catalog.stage_matching_body(entry)?
                    {
                        staged.persist(cache)?;
                    }
                }
            }
        }
        for (path, previous) in &manifest {
            if relative_paths.contains(path.as_str()) {
                continue;
            }
            self.remove_deleted(&root, &catalog, path, previous, backup_deleted)?;
        }
        if peer.is_repository() {
            self.install_directories(&mut catalog, &root, discover || mode != SyncMode::Full)?;
        }
        drop(guard);
        let policy = catalog.load_storage()?;
        if policy.options.idle_days != 0 {
            Storage::update(&self.receiver.state, |saved| {
                for entry in &entries {
                    if manifest.contains_key(&entry.path) {
                        saved
                            .accessed
                            .entry(entry.path.clone())
                            .or_insert_with(storage::now);
                    }
                }
            })?;
        }
        let packed = policy.kind == Some(StorageKind::Blocks);
        let stored = if incremental {
            crate::blocks::stored_subset(&self.receiver.state, &entries)?
        } else if packed {
            crate::blocks::cached_hashes(&self.receiver.state)?
        } else {
            Default::default()
        };
        let mut downloaded_bytes = 0_u64;
        let mut unavailable = 0usize;
        let mut release_error = None;
        let mut session = crate::network::parts::batch::Session::default();
        for chunk in entries.chunks(128) {
            let released = catalog.released_batch(chunk)?;
            let mut completed = Vec::new();
            let mut handled = BTreeSet::new();
            if packed && mode == SyncMode::Full && !session.disabled {
                let candidates = chunk
                    .iter()
                    .filter(|entry| {
                        manifest.get(&entry.path) != Some(&entry.hash)
                            && !stored.contains(&entry.hash)
                            && !released.contains(&entry.path)
                            && root
                                .symlink_metadata(&entry.path)
                                .is_err_and(|e| e.kind() == io::ErrorKind::NotFound)
                    })
                    .cloned()
                    .collect();
                let (done, bytes) = self
                    .fetch_blocks(
                        &mut catalog,
                        peer,
                        &mut session,
                        candidates,
                        &manifest,
                        &root,
                    )
                    .await?;
                handled = done;
                downloaded_bytes = downloaded_bytes.saturating_add(bytes);
            }
            for entry in chunk {
                if handled.contains(entry.path.as_str()) {
                    continue;
                }
                let was_released = released.contains(&entry.path);
                let availability = policy.policy(&entry.path);
                if mode == SyncMode::Selective && policy.should_release(&entry.path) {
                    let resident = (packed && stored.contains(&entry.hash))
                        || root.symlink_metadata(&entry.path).is_ok_and(|meta| {
                            meta.is_file() && !crate::catalog::needs_recall(&meta)
                        });
                    if resident && let Err(err) = self.release_copy(&entry.path, true).await {
                        release_error.get_or_insert_with(|| {
                            err.context(format!("「{}」自动释放失败，将在下一轮重试", entry.path))
                        });
                    }
                    continue;
                }
                if mode == SyncMode::Selective
                    && !force
                    && availability != Some(Availability::Pinned)
                    && was_released
                {
                    continue;
                }
                let previous = manifest.get(&entry.path);
                if mode == SyncMode::Selective
                    && availability.is_none()
                    && previous != Some(&entry.hash)
                {
                    continue;
                }
                if packed
                    && previous == Some(&entry.hash)
                    && stored.contains(&entry.hash)
                    && !was_released
                {
                    if root.symlink_metadata(&entry.path).is_ok()
                        && hash_file(&root, &entry.path)?.as_ref() == Some(&entry.hash)
                    {
                        self.track_local(std::slice::from_ref(entry))?;
                    }
                    continue;
                }
                if !force
                    && previous == Some(&entry.hash)
                    && let Ok(meta) = root.symlink_metadata(&entry.path)
                    && meta.is_file()
                    && !crate::catalog::needs_recall(&meta)
                {
                    // A timestamp-only refresh must preserve locally edited bodies.
                    if times_need_update(&meta, entry)
                        && hash_file(&root, &entry.path)?.as_ref() == Some(&entry.hash)
                    {
                        apply_existing_times(&root, entry)?;
                    }
                    continue;
                }
                let local = hash_file(&root, &entry.path)?;
                if local.as_ref() != Some(&entry.hash) {
                    // An Explorer operation can arrive while we wait for a peer.
                    // Leave a late disappearance for the next monitored scan.
                    if peer.is_repository()
                        && !packed
                        && mode == SyncMode::Full
                        && !force
                        && previous == Some(&entry.hash)
                        && local.is_none()
                        && (!discover || self.local_index.lock().unwrap().contains_key(&entry.path))
                        && !was_released
                        && root
                            .symlink_metadata(&entry.path)
                            .is_err_and(|e| e.kind() == io::ErrorKind::NotFound)
                    {
                        continue;
                    }
                    if mode == SyncMode::Selective && availability.is_none() {
                        continue;
                    }
                    let Some(job) = self.downloads.begin(&entry.path, false) else {
                        checkpoint = None;
                        continue;
                    };
                    let result = job
                        .fetch(async {
                            let direct = packed
                                && !was_released
                                && !stored.contains(&entry.hash)
                                && !self
                                    .receiver
                                    .state
                                    .join("cache")
                                    .join(&entry.hash)
                                    .try_exists()?;
                            let body =
                                Box::pin(self.fetch_one(&mut catalog, peer, entry, direct)).await?;
                            Ok((body, self.lock().await?))
                        })
                        .await;
                    let ((cached, received), _guard) = match result {
                        Ok(Some(download)) => download,
                        Ok(None) => {
                            checkpoint = None;
                            continue;
                        }
                        Err(error) if error.is::<MissingBody>() => {
                            unavailable += 1;
                            continue;
                        }
                        Err(error) => return Err(error),
                    };
                    downloaded_bytes = downloaded_bytes.saturating_add(received);
                    if catalog.skip_download(entry)? {
                        continue;
                    }
                    match cached {
                        batch::Body::Cache(path) => {
                            self.install_file(&root, entry, &path, previous)?
                        }
                        batch::Body::Manifest(plan, transfer) => {
                            catalog.download_sources(peer, entry)?;
                            let config = catalog.storage_config()?;
                            ensure!(
                                config.kind == Some(StorageKind::Blocks)
                                    && config.rebuilding.is_none(),
                                "存储布局已变化"
                            );
                            let mut db = crate::blocks::open(&self.receiver.state)?;
                            match crate::blocks::record_manifest(
                                &mut db,
                                entry,
                                &plan,
                                config.options.history_limit,
                            ) {
                                Ok(()) => {
                                    if let Some(t) = transfer {
                                        t.complete();
                                    }
                                }
                                Err(err) => {
                                    // 清单与已签发摘要不一致时，不再向同一来源请求这份清单。
                                    drop(db);
                                    drop(transfer);
                                    drop(_guard);
                                    eprintln!("无法使用分块清单，回退到文件传输：{err:#}");
                                    let (path, bytes) = Box::pin(self.receiver.get_with_mode(
                                        &mut catalog,
                                        peer,
                                        entry,
                                        false,
                                    ))
                                    .await?;
                                    downloaded_bytes = downloaded_bytes.saturating_add(bytes);
                                    let _lock = self.lock().await?;
                                    if catalog.skip_download(entry)? {
                                        continue;
                                    }
                                    self.install_file(&root, entry, &path, previous)?;
                                }
                            }
                        }
                    }
                    // 普通文件已对用户可见，必须在解开安装锁前记录。分块目录可从版本表恢复。
                    if !packed {
                        catalog.complete_batch(&[(entry, true)])?;
                        continue;
                    }
                } else {
                    apply_existing_times(&root, entry)?;
                }
                if previous != Some(&entry.hash) || local.as_ref() != Some(&entry.hash) {
                    completed.push((entry, local.as_ref() != Some(&entry.hash)));
                }
            }
            catalog.complete_batch(&completed)?;
        }
        session.close().await;
        if !packed && peer.is_repository() {
            external::remember(&catalog, &root, &entries, discover)?;
        }
        if packed {
            Catalog::collect_in_background(&self.receiver.state, None).await?;
        }
        self.index_local(&entries).await?;
        if policy.kind.is_some() && policy.options.history_days > 0 {
            crate::blocks::apply_retention(&self.receiver.state, policy.options)?;
        }
        if let Err(error) = self.report_inventory(peer, &entries).await {
            eprintln!("inventory refresh failed, keeping previous reports: {error:#}");
        }
        if let Some(err) = conflict_error.or(release_error) {
            return Err(err);
        }
        if unavailable > 0 {
            return Err(anyhow::Error::new(MissingBody)
                .context(format!("已同步可用内容，另有 {unavailable} 个文件等待重试")));
        }
        if let Some(checkpoint) = checkpoint {
            catalog.acknowledge(checkpoint.serial)?;
        }
        Ok(FolderSyncReport {
            peers,
            files: total_files,
            downloaded_bytes,
        })
    }
}

pub(crate) fn publish_locked(
    receiver: &Receiver,
    edits: BTreeMap<String, Option<FileEntry>>,
    rename: Option<&crate::rename::Pending>,
) -> Result<Vec<FileEntry>> {
    publish_tree_locked(receiver, edits, &BTreeSet::new(), rename)
}

pub(crate) fn publish_tree_locked(
    receiver: &Receiver,
    edits: BTreeMap<String, Option<FileEntry>>,
    dirs: &BTreeSet<String>,
    rename: Option<&crate::rename::Pending>,
) -> Result<Vec<FileEntry>> {
    publish_changes_locked(receiver, edits, dirs, rename, &BTreeMap::new())
}

fn publish_changes_locked(
    receiver: &Receiver,
    edits: BTreeMap<String, Option<FileEntry>>,
    dirs: &BTreeSet<String>,
    rename: Option<&crate::rename::Pending>,
    moves: &BTreeMap<String, String>,
) -> Result<Vec<FileEntry>> {
    let mut catalog = Catalog::open(&receiver.state)?;
    let (peer, replica) = catalog.replica_owner()?.context("no active share")?;
    let key = Catalog::open(&receiver.identity_state)?.identity()?;
    let view = if peer.is_repository() && rename.is_none() {
        let paths = edits
            .keys()
            .chain(dirs)
            .chain(moves.values())
            .cloned()
            .collect();
        catalog.member_paths(&paths)?
    } else {
        catalog.member_view()?
    };
    let base = if peer.is_repository() {
        Vec::new()
    } else {
        catalog.signed_base(replica.ticket.share)?.1
    };
    let versions: BTreeMap<_, _> = base.iter().map(|e| (&e.path, &e.hash)).collect();
    let mut changes = Vec::new();
    for (path, file) in edits {
        crate::catalog::validate_path(&path)?;
        let hash = versions.get(&path).copied().cloned();
        let mut change = view.sign(&key, &replica.ticket, replica.revision(), path, hash, file)?;
        if peer.is_repository() && change.file.is_some() {
            let old = rename.and_then(|plan| {
                plan.items().find_map(|item| {
                    let suffix = change.path.strip_prefix(&item.destination)?;
                    (suffix.is_empty() || suffix.starts_with('/'))
                        .then(|| format!("{}{suffix}", item.source))
                })
            });
            let source = old
                .as_ref()
                .or_else(|| moves.get(&change.path))
                .unwrap_or(&change.path);
            if let Some(previous) = view.pending.get(source).filter(|c| c.file.is_some()) {
                change.inherit(&key, previous);
            }
        }
        change.verify(peer.id, replica.ticket.share)?;
        changes.push(change);
    }
    for path in dirs {
        let change = view.sign_directory(&key, &replica.ticket, path.clone())?;
        change.verify(peer.id, replica.ticket.share)?;
        changes.push(change);
    }
    let operation = match rename {
        None if !moves.is_empty() => crate::catalog::IndexWrite::Observed(moves),
        None => crate::catalog::IndexWrite::Update(None),
        Some(plan) => crate::catalog::IndexWrite::Rename(plan),
    };
    catalog.write_index(
        peer,
        &base,
        operation,
        Some(&replica),
        changes,
        view.offline,
    )
}

fn times_need_update(metadata: &cap_std::fs::Metadata, entry: &FileEntry) -> bool {
    let Some(times) = &entry.times else {
        return false;
    };
    let different = |current: io::Result<cap_std::time::SystemTime>,
                     wanted: Option<crate::catalog::FileTimestamp>| {
        wanted
            .and_then(|time| time.system_time())
            .is_some_and(|wanted| {
                current.ok().is_none_or(|current| {
                    let current = current.into_std();
                    current
                        .duration_since(wanted)
                        .or_else(|_| wanted.duration_since(current))
                        .is_ok_and(|delta| delta.as_nanos() >= 100)
                })
            })
    };
    different(metadata.modified(), times.modified)
        || (cfg!(windows) && different(metadata.created(), times.created))
}

fn apply_existing_times(root: &Dir, entry: &FileEntry) -> Result<()> {
    if times_need_update(&root.symlink_metadata(&entry.path)?, entry) {
        let file = root.open_with(&entry.path, cap_std::fs::OpenOptions::new().write(true))?;
        apply_times(&file.into_std(), entry)?;
    }
    Ok(())
}

pub(crate) fn apply_times(file: &File, entry: &FileEntry) -> Result<()> {
    let Some(times) = &entry.times else {
        return Ok(());
    };
    let mut values = FileTimes::new();
    if let Some(time) = times.modified.and_then(|time| time.system_time()) {
        values = values.set_modified(time);
    }
    #[cfg(windows)]
    if let Some(time) = times.created.and_then(|time| time.system_time()) {
        use std::os::windows::fs::FileTimesExt;
        values = values.set_created(time);
    }
    file.set_times(values)
        .with_context(|| format!("preserve timestamps for {}", entry.path))
}

pub(crate) fn hash_file(root: &Dir, path: &str) -> Result<Option<String>> {
    match root.symlink_metadata(path) {
        Ok(meta) if meta.is_file() && !crate::catalog::needs_recall(&meta) => {}
        Ok(_) => return Ok(None),
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) =>
        {
            return Ok(None);
        }
        Err(error) => return Err(error.into()),
    }
    if root.canonicalize(path)? != Path::new(path) {
        return Ok(None);
    }
    let mut hash = blake3::Hasher::new();
    io::copy(&mut root.open(path)?, &mut hash)?;
    Ok(Some(hash.finalize().to_hex().to_string()))
}

fn ensure_parents(root: &Dir, root_path: &Path, target: &Path) -> Result<()> {
    let mut path = PathBuf::new();
    for component in target.components() {
        path.push(component);
        match root.symlink_metadata(&path) {
            Ok(meta) if meta.is_dir() && !meta.is_symlink() => {
                ensure!(
                    root.canonicalize(&path)? == path,
                    "invalid local parent directory"
                );
                continue;
            }
            Ok(_) => archive(
                root,
                root_path,
                path.to_str().context("invalid folder path")?,
                "conflicts",
            )?,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        root.create_dir(&path)?;
    }
    Ok(())
}

pub(crate) fn temporary_slot(
    root: &Dir,
    root_path: &Path,
    category: &str,
) -> Result<(NamedTempFile, PathBuf)> {
    let directory = Path::new(METADATA).join(category);
    match root.create_dir(&directory) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error.into()),
    }
    ensure!(
        root.canonicalize(&directory)? == directory,
        "invalid metadata subdirectory"
    );
    // A unique slot also preserves older backups with the same name.
    let temp = NamedTempFile::new_in(root_path.join(&directory))?;
    let slot = directory.join(temp.path().file_name().context("invalid temporary path")?);
    Ok((temp, slot))
}

fn archive(root: &Dir, root_path: &Path, path: &str, category: &str) -> Result<()> {
    let (temp, slot) = temporary_slot(root, root_path, category)?;
    let unique = slot.file_name().context("invalid backup path")?;
    let folder = Path::new(METADATA)
        .join(category)
        .join(format!("{}-backup", unique.to_string_lossy()));
    root.create_dir(&folder)?;
    let original = Path::new(path).file_name().context("invalid backup name")?;
    root.rename(path, root, folder.join(original))?;
    drop(temp);
    Ok(())
}

/// Bind a destructive request to the complete set of paths and versions the user saw.
pub(crate) fn deletion_digest(path: &str, files: &BTreeMap<String, String>) -> Result<String> {
    crate::catalog::validate_path(path)?;
    let prefix = format!("{path}/");
    ensure!(!files.is_empty(), "没有可删除的索引文件");
    for (file, hash) in files {
        crate::catalog::validate_path(file)?;
        crate::catalog::validate_hash(hash)?;
        ensure!(
            file == path || file.starts_with(&prefix),
            "文件超出所选范围"
        );
    }
    Ok(blake3::hash(&serde_json::to_vec(files)?)
        .to_hex()
        .to_string())
}

/// A path can be replaced during a peer lookup or thumbnail generation.
/// Detach into a private slot and verify the detached body, so a replacement
/// at the original path is never removed. Never recursively clean a failed slot.
pub(crate) fn remove_verified(root: &Dir, state: &Path, path: &str, expected: &str) -> Result<()> {
    crate::catalog::validate_path(path)?;
    ensure!(
        root.symlink_metadata(path)?.is_file() && root.canonicalize(path)? == Path::new(path),
        "文件类型或路径已改变，已取消移除"
    );
    let slot = tempfile::Builder::new()
        .prefix("pending-release-")
        .tempdir_in(state)?
        .keep();
    let relative = Path::new(METADATA).join(slot.file_name().context("暂存目录无效")?);
    let name = Path::new(path)
        .file_name()
        .and_then(|s| s.to_str())
        .context("文件名无效")?;
    let staged = root.open_dir(&relative)?;
    if let Err(error) = root.rename(path, &staged, name) {
        drop(staged);
        let _ = root.remove_dir(&relative);
        return Err(error.into());
    }
    let outcome = (|| -> Result<()> {
        ensure!(
            hash_file(&staged, name)?.as_deref() == Some(expected),
            "文件已发生变化，已取消移除"
        );
        staged.remove_file(name)?;
        Ok(())
    })();
    if let Err(error) = outcome {
        // Never replace a file recreated by the user during verification.
        if restore_staged(&staged, name, root, path).is_err() {
            return Err(error.context(format!("已保留暂存副本，请检查 {}", slot.display())));
        }
        drop(staged);
        let _ = root.remove_dir(&relative);
        return Err(error);
    }
    drop(staged);
    let _ = root.remove_dir(&relative);
    Ok(())
}

fn restore_staged(staged: &Dir, name: &str, root: &Dir, path: &str) -> Result<()> {
    ensure!(staged.symlink_metadata(name)?.is_file(), "暂存文件已改变");
    #[cfg(target_os = "android")]
    {
        // Android can deny hard links even within the same writable directory.
        // Resolve the parent under the capability before using renameat2.
        let path = Path::new(path);
        let parent = path.parent().context("缺少原目录")?;
        let target = if parent.as_os_str().is_empty() {
            root.try_clone()?
        } else {
            ensure!(root.canonicalize(parent)? == parent, "原目录已改变");
            root.open_dir(parent)?
        };
        rustix::fs::renameat_with(
            staged,
            name,
            &target,
            path.file_name().context("文件名无效")?,
            rustix::fs::RenameFlags::NOREPLACE,
        )?;
    }
    #[cfg(not(target_os = "android"))]
    {
        staged.hard_link(name, root, path)?;
        let _ = staged.remove_file(name);
    }
    Ok(())
}

/// Only remove verified regular files. Never recurse into unindexed directories.
pub(crate) fn remove_copy(
    root: &Dir,
    state: &Path,
    path: &str,
    expected: &str,
    backup: bool,
) -> Result<()> {
    if backup && Catalog::open(state)?.storage_config()?.options.block_store {
        return crate::snapshots::recycle(state, root, path, expected);
    }
    let file = Path::new(path);
    if backup {
        archive_copy(root, path, file)?;
    } else {
        remove_verified(root, state, path, expected)?;
    }
    let managed = Storage::load(state)?.managed_dirs;
    for parent in file.ancestors().skip(1) {
        if parent.as_os_str().is_empty()
            || parent.to_str().is_some_and(|p| managed.contains(p))
            || root.remove_dir(parent).is_err()
        {
            break;
        }
    }
    Ok(())
}

fn archive_copy(root: &Dir, path: impl AsRef<Path>, file: &Path) -> Result<()> {
    let mut folder = PathBuf::new();
    let parent = Path::new(METADATA)
        .join("backup")
        .join(file.parent().unwrap_or(Path::new("")));
    for component in parent.components() {
        folder.push(component);
        match root.create_dir(&folder) {
            Ok(()) => {}
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
            Err(err) => return Err(err.into()),
        }
        ensure!(
            root.symlink_metadata(&folder)?.is_dir() && root.canonicalize(&folder)? == folder,
            "备份目录无效，已保留原文件"
        );
    }
    let stamp = storage::now();
    let stem = file.file_stem().context("文件名无效")?.to_string_lossy();
    let ext = file
        .extension()
        .map_or(String::new(), |ext| format!(".{}", ext.to_string_lossy()));
    for number in 0.. {
        let extra = if number == 0 {
            String::new()
        } else {
            format!("-{number}")
        };
        let dest = folder.join(format!("{stem}-{stamp}{extra}{ext}"));
        match root.symlink_metadata(&dest) {
            Ok(_) => continue,
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(err.into()),
        }
        root.rename(path, root, dest)?;
        break;
    }
    Ok(())
}

#[cfg(test)]
mod release_tests {
    use super::*;

    #[test]
    fn late_edit_survives_verified_removal_and_disabled_backups() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let state = metadata_directory(dir.path())?;
        let root = Dir::open_ambient_dir(dir.path(), ambient_authority())?;
        root.create_dir("sub")?;
        let path = "sub/本地.txt";
        root.write(path, b"original")?;
        let expected = hash_file(&root, path)?.unwrap();
        root.write(path, b"new edit")?;
        assert!(remove_copy(&root, &state, path, &expected, false).is_err());
        assert_eq!(root.read(path)?, b"new edit");
        assert!(fs::read_dir(&state)?.next().is_none());
        let updated = hash_file(&root, path)?.unwrap();
        remove_verified(&root, &state, path, &updated)?;
        assert!(!dir.path().join(path).exists());
        assert!(fs::read_dir(&state)?.next().is_none());
        Ok(())
    }

    #[test]
    fn release_rollback_preserves_a_recreated_file() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = Dir::open_ambient_dir(dir.path(), ambient_authority())?;
        root.create_dir("staged")?;
        let staged = root.open_dir("staged")?;
        staged.write("file", b"late edit")?;
        root.write("file", b"replacement")?;
        assert!(restore_staged(&staged, "file", &root, "file").is_err());
        assert_eq!(root.read("file")?, b"replacement");
        assert_eq!(staged.read("file")?, b"late edit");
        Ok(())
    }

    #[test]
    fn a_directory_replacing_the_file_is_never_removed() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let state = metadata_directory(dir.path())?;
        let root = Dir::open_ambient_dir(dir.path(), ambient_authority())?;
        root.create_dir("document")?;
        root.write("document/new", b"unsynced")?;
        assert!(remove_verified(&root, &state, "document", "hash").is_err());
        assert_eq!(root.read("document/new")?, b"unsynced");
        Ok(())
    }

    #[tokio::test]
    async fn second_install_can_reuse_the_first_path_after_cache_retirement() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let device = Receiver::open_device(&dir.path().join("state"))?;
        let working = dir.path().join("repo");
        fs::create_dir(&working)?;
        fs::write(working.join("first"), "local")?;
        let repo = FolderReplica::open(&device, &working)?;
        repo.initialize_files()?;
        repo.create_repository().await?;
        let root = Dir::open_ambient_dir(&working, ambient_authority())?;
        let mut entry = Catalog::open(&repo.receiver.state)?.lookup("first")?.1;
        let cached = repo.receiver.state.join("cache").join(&entry.hash);
        assert!(!cached.exists());
        entry.path = "second".into();
        repo.install_file(&root, &entry, &cached, None)?;
        assert_eq!(root.read("second")?, b"local");
        root.write("first", b"other")?;
        assert_eq!(root.read("second")?, b"local");
        entry.path = "third".into();
        assert!(repo.install_file(&root, &entry, &cached, None).is_err());
        assert!(!working.join("third").exists());
        Ok(())
    }

    #[tokio::test]
    async fn automatic_release_rechecks_the_latest_policy_after_a_scan() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let device = Receiver::open_device(&dir.path().join("state"))?;
        let working = dir.path().join("repo");
        fs::create_dir(&working)?;
        fs::write(working.join("doc"), "local")?;
        let repo = FolderReplica::open(&device, &working)?;
        repo.create_repository().await?;
        repo.set_sync_mode(SyncMode::Selective)?;
        repo.set_policy("doc", Availability::Online)?;
        let observed = Storage::load(&repo.receiver.state)?;
        repo.pin_paths(vec!["doc".into()])?;
        assert!(observed.should_release("doc"));
        assert_eq!(repo.release_copy("doc", true).await?, 0);
        assert_eq!(fs::read(working.join("doc"))?, b"local");
        Ok(())
    }
}
