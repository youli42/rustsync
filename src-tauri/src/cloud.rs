//! Files use their working tree. Packed stores can optionally project a writable mount.
mod directories;
pub mod navigation;
mod working;
mod writeback;
use super::{Desktop, Repository, message};
use rustsync::FileStatus;
use rustsync::StorageKind;
use std::{
    collections::{BTreeMap, HashMap},
    fs,
    io::{Read, Seek, SeekFrom},
    mem::{offset_of, size_of, size_of_val},
    os::windows::fs::MetadataExt,
    path::{Path, PathBuf},
    sync::{
        Arc, LazyLock, Mutex, Weak,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use windows::{
    Storage::{Provider::*, StorageFolder},
    Win32::{
        Foundation::*,
        Security::{Authorization::ConvertSidToStringSidW, *},
        Storage::{CloudFilters::*, FileSystem::*},
        System::{Threading::*, WinRT::*},
    },
    core::{HSTRING, PCWSTR, PWSTR},
};
type Result<T> = std::result::Result<T, String>;

struct Apartment;
impl Apartment {
    fn enter() -> Result<Self> {
        unsafe { RoInitialize(RO_INIT_MULTITHREADED) }.map_err(message)?;
        Ok(Self)
    }
}
impl Drop for Apartment {
    fn drop(&mut self) {
        unsafe { RoUninitialize() }
    }
}

fn user_sid() -> windows::core::Result<String> {
    // TOKEN_USER followed by a SID (maximum 68 bytes). Keep pointer alignment.
    unsafe {
        let mut token = HANDLE::default();
        OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token)?;
        let mut buf = [0usize; 64];
        let mut len = 0;
        let result = GetTokenInformation(
            token,
            TokenUser,
            Some(buf.as_mut_ptr().cast()),
            size_of_val(&buf) as u32,
            &mut len,
        );
        let _ = CloseHandle(token);
        result?;
        let mut sid = PWSTR::null();
        ConvertSidToStringSidW((*buf.as_ptr().cast::<TOKEN_USER>()).User.Sid, &mut sid)?;
        let value = sid.to_string();
        LocalFree(Some(HLOCAL(sid.0.cast())));
        Ok(value?)
    }
}

fn root_id(path: &Path) -> Result<HSTRING> {
    Ok(format!(
        "RustSync!{}!{}",
        user_sid().map_err(message)?,
        blake3::hash(path.as_os_str().as_encoded_bytes())
    )
    .into())
}

fn shell_path(path: &Path) -> Result<HSTRING> {
    let text = path.to_str().ok_or("路径包含无效字符")?;
    let text = text.strip_prefix(r"\\?\").unwrap_or(text);
    if text.as_bytes().get(1) != Some(&b':') {
        return Err("请使用本机 NTFS 磁盘上的目录".into());
    }
    Ok(text.into())
}

pub(super) fn video_cover(path: &Path) -> Result<Vec<u8>> {
    use windows::Storage::{
        FileProperties::{ThumbnailMode, ThumbnailType},
        StorageFile,
        Streams::DataReader,
    };
    let _apartment = Apartment::enter()?;
    let file = StorageFile::GetFileFromPathAsync(&shell_path(path)?)
        .and_then(|op| op.join())
        .map_err(message)?;
    let thumbnail = file
        .GetThumbnailAsyncOverloadDefaultOptions(ThumbnailMode::VideosView, 512)
        .and_then(|op| op.join())
        .map_err(message)?;
    let size = thumbnail.Size().map_err(message)?;
    if thumbnail.Type().map_err(message)? != ThumbnailType::Image
        || !(1..=2_097_152).contains(&size)
    {
        return Err("系统未提供视频封面".into());
    }
    let reader = DataReader::CreateDataReader(&thumbnail.GetInputStreamAt(0).map_err(message)?)
        .map_err(message)?;
    let loaded = reader
        .LoadAsync(size as u32)
        .and_then(|op| op.join())
        .map_err(message)?;
    if u64::from(loaded) != size {
        return Err("视频封面读取不完整".into());
    }
    let mut bytes = vec![0; loaded as usize];
    reader.ReadBytes(&mut bytes).map_err(message)?;
    rustsync::normalize_cover(&bytes)
        .ok_or_else(|| format!("无法解码视频封面 ({:02x?})", &bytes[..bytes.len().min(8)]))
}

fn root_policy(
    path: &HSTRING,
    marker: &blake3::Hash,
) -> Result<Option<CF_HYDRATION_POLICY_PRIMARY>> {
    let mut buffer = [0u64; 1600];
    let mut returned = 0;
    if unsafe {
        CfGetSyncRootInfoByPath(
            path,
            CF_SYNC_ROOT_INFO_STANDARD,
            buffer.as_mut_ptr().cast(),
            size_of_val(&buffer) as u32,
            Some(&mut returned),
        )
    }
    .is_ok()
    {
        let start = offset_of!(CF_SYNC_ROOT_STANDARD_INFO, SyncRootIdentity);
        let info = unsafe { buffer.as_ptr().cast::<CF_SYNC_ROOT_STANDARD_INFO>().read() };
        if info.SyncRootIdentityLength == 32
            && returned as usize >= start + 32
            && unsafe {
                buffer
                    .as_ptr()
                    .cast::<u8>()
                    .add(start)
                    .cast::<[u8; 32]>()
                    .read_unaligned()
            } == *marker.as_bytes()
        {
            return Ok(Some(info.HydrationPolicy.Primary));
        }
        return Err("目录已属于其他云盘，请选择独立的本地空目录".into());
    }
    Ok(None)
}

fn register_policy(
    root: &Path,
    name: &str,
    new: bool,
    policy: StorageProviderHydrationPolicy,
    working_tree: bool,
) -> Result<bool> {
    let mut upgrade = false;
    let id = root_id(root)?;
    let path = shell_path(root)?;
    // Explorer caches WinRT registrations. Query the file system as well,
    // so an immediate restart can reconnect without taking over a foreign root.
    let marker = blake3::hash(id.to_string_lossy().as_bytes());
    if let Some(primary) = root_policy(&path, &marker)? {
        if new {
            return Err("目录已注册，请选择独立的本地空目录".into());
        }
        if primary == CF_HYDRATION_POLICY_PARTIAL {
            return Ok(false);
        }
        upgrade = true;
    }
    if !upgrade
        && let Ok(existing) = StorageProviderSyncRootManager::GetSyncRootInformationForId(&id)
    {
        if new || existing.Path().and_then(|p| p.Path()).map_err(message)? != path {
            return Err("该同步根已被注册，请选择另一个空目录".into());
        }
        if existing.HydrationPolicy().map_err(message)? == policy {
            return Ok(false);
        }
        upgrade = true;
    }
    if !working_tree && !upgrade && !new && fs::read_dir(root).map_err(message)?.next().is_some() {
        return Err("系统注册记录已丢失，无法接管非空目录，请关闭后重新选择空目录。".into());
    }
    let folder = StorageFolder::GetFolderFromPathAsync(&path)
        .and_then(|a| a.join())
        .map_err(message)?;
    if !upgrade && StorageProviderSyncRootManager::GetSyncRootInformationForFolder(&folder).is_ok()
    {
        return Err("目录已属于其他云盘，请选择独立的本地空目录".into());
    }
    let info = StorageProviderSyncRootInfo::new().map_err(message)?;
    info.SetId(&id).map_err(message)?;
    let context = windows::Storage::Streams::DataWriter::new().map_err(message)?;
    context.WriteBytes(marker.as_bytes()).map_err(message)?;
    info.SetContext(&context.DetachBuffer().map_err(message)?)
        .map_err(message)?;
    info.SetPath(&folder).map_err(message)?;
    info.SetDisplayNameResource(&format!("RustSync · {name}").into())
        .map_err(message)?;
    info.SetIconResource(
        &format!("{},0", std::env::current_exe().map_err(message)?.display()).into(),
    )
    .map_err(message)?;
    info.SetVersion(&"1.0".into()).map_err(message)?;
    info.SetHydrationPolicy(policy).map_err(message)?;
    info.SetPopulationPolicy(StorageProviderPopulationPolicy::AlwaysFull)
        .map_err(message)?;
    info.SetInSyncPolicy(
        StorageProviderInSyncPolicy::FileLastWriteTime
            | StorageProviderInSyncPolicy::FileReadOnlyAttribute,
    )
    .map_err(message)?;
    info.SetAllowPinning(true).map_err(message)?;
    StorageProviderSyncRootManager::Register(&info).map_err(message)?;
    Ok(!upgrade)
}

// Context is an opaque number, never a borrowed pointer. A late CF callback
// cannot dereference a freed connection or silently use a new repository.
type Identity = [u8; 64];
struct Context {
    working_tree: bool,
    volume_path: String,
    repo: Weak<Repository>,
    removed: Mutex<std::collections::HashSet<Identity>>,
    hydrated: Mutex<HashMap<Identity, std::time::Instant>>,
    bodies: Mutex<HashMap<Identity, Weak<Body>>>,
    files: Mutex<HashMap<Identity, Arc<FileStatus>>>,
    error: Mutex<Option<String>>,
    runtime: tokio::runtime::Handle,
}
type Body = Mutex<Option<fs::File>>;
impl Context {
    // Concurrent reads share one verified temporary body. The last reader
    // closes it, so Free up space does not leave a second persistent cache.
    fn verified(&self, id: Identity, file: &FileStatus) -> Result<Arc<Body>> {
        let repo = self.repo.upgrade().ok_or("仓库已关闭")?;
        let shared = {
            let mut bodies = self.bodies.lock().unwrap();
            if let Some(body) = bodies.get(&id).and_then(Weak::upgrade) {
                body
            } else {
                bodies.retain(|_, entry| entry.strong_count() > 0);
                let body = Arc::new(Mutex::new(None));
                bodies.insert(id, Arc::downgrade(&body));
                body
            }
        };
        let mut guard = shared.lock().unwrap();
        if guard.is_none() {
            let mut body = self
                .runtime
                .block_on(async {
                    tokio::time::timeout(
                        Duration::from_secs(120),
                        repo.folder.cloud_body(&file.path, &file.content_hash),
                    )
                    .await
                })
                .map_err(message)?
                .map_err(message)?;
            body.rewind().map_err(message)?;
            let mut hash = blake3::Hasher::new();
            hash.update_reader(&mut body).map_err(message)?;
            if hash.finalize().to_hex().as_str() != file.content_hash {
                return Err("文件内容已变化，等待重新同步".into());
            }
            *guard = Some(body);
        }
        drop(guard);
        Ok(shared)
    }
}
static NEXT: AtomicUsize = AtomicUsize::new(1);
static CONNECTIONS: LazyLock<Mutex<HashMap<usize, Weak<Context>>>> =
    LazyLock::new(Default::default);

struct Request {
    key: CF_CONNECTION_KEY,
    transfer: i64,
    request: i64,
    offset: i64,
    length: i64,
}
impl Request {
    fn send(&self, data: Option<&[u8]>) -> Result<()> {
        let info = CF_OPERATION_INFO {
            StructSize: size_of::<CF_OPERATION_INFO>() as u32,
            Type: CF_OPERATION_TYPE_TRANSFER_DATA,
            ConnectionKey: self.key,
            TransferKey: self.transfer,
            RequestKey: self.request,
            ..Default::default()
        };
        let transfer = CF_OPERATION_PARAMETERS_0_0 {
            CompletionStatus: if data.is_some() {
                STATUS_SUCCESS
            } else {
                STATUS_CLOUD_FILE_UNSUCCESSFUL
            },
            Buffer: data.map_or(std::ptr::null(), |b| b.as_ptr().cast()),
            Offset: self.offset,
            Length: data.map_or(self.length, |b| b.len() as i64),
            ..Default::default()
        };
        let mut params = CF_OPERATION_PARAMETERS {
            ParamSize: (offset_of!(CF_OPERATION_PARAMETERS, Anonymous) + size_of_val(&transfer))
                as u32,
            Anonymous: CF_OPERATION_PARAMETERS_0 {
                TransferData: transfer,
            },
        };
        unsafe { CfExecute(&info, &mut params) }.map_err(message)
    }
    fn fetch(&mut self, ctx: &Context, id: Identity) -> Result<()> {
        ctx.repo.upgrade().ok_or("仓库已关闭")?.require_running()?;
        let file = ctx
            .files
            .lock()
            .unwrap()
            .get(&id)
            .cloned()
            .ok_or("占位文件已过期")?;

        if self.offset < 0
            || self.length <= 0
            || self
                .offset
                .checked_add(self.length)
                .is_none_or(|n| n as u64 > file.size)
        {
            return Err("读取范围无效".into());
        }
        // A pinned revision being replaced already has a verified, staged body.
        let staged = ctx.bodies.lock().unwrap().get(&id).and_then(Weak::upgrade);
        if staged.is_none() {
            let repo = ctx.repo.upgrade().ok_or("仓库已关闭")?;
            while self.length > 0 {
                let n = self.length.min(8 * 1024 * 1024) as usize;
                let bytes = ctx
                    .runtime
                    .block_on(async {
                        tokio::time::timeout(
                            Duration::from_secs(120),
                            repo.folder.cloud_range(
                                &file.path,
                                &file.content_hash,
                                self.offset as u64,
                                n,
                            ),
                        )
                        .await
                    })
                    .map_err(message)?
                    .map_err(message)?;
                let Some(bytes) = bytes else { break };
                self.send(Some(&bytes))?;
                self.offset += n as i64;
                self.length -= n as i64;
            }
            if self.length == 0 {
                return Ok(());
            }
        }
        let shared = ctx.verified(id, &file)?;
        let mut guard = shared.lock().unwrap();
        let body = guard.as_mut().ok_or("文件不可用")?;
        body.seek(SeekFrom::Start(self.offset as u64))
            .map_err(message)?;
        let mut buf = vec![0; 1024 * 1024];
        while self.length > 0 {
            let n = buf.len().min(self.length as usize);
            body.read_exact(&mut buf[..n]).map_err(message)?;
            self.send(Some(&buf[..n]))?;
            self.length -= n as i64;
            self.offset += n as i64;
        }
        Ok(())
    }
}

// Windows reports a move out of the root (including moves to the shell
// recycle bin) as a rename, sometimes with no completion callback. Acknowledge
// promptly; the worker requires both disappearance and explicit user approval.
unsafe extern "system" fn renaming(
    info: *const CF_CALLBACK_INFO,
    params: *const CF_CALLBACK_PARAMETERS,
) {
    let info = unsafe { &*info };
    let rename = unsafe { (*params).Anonymous.Rename };
    let mut status = STATUS_SUCCESS;
    let mut leaving = None;
    if rename
        .Flags
        .contains(CF_CALLBACK_RENAME_FLAG_SOURCE_IN_SCOPE)
        && info.FileIdentityLength == 64
        && !info.FileIdentity.is_null()
        && let Some(ctx) = CONNECTIONS
            .lock()
            .ok()
            .and_then(|m| m.get(&(info.CallbackContext as usize))?.upgrade())
    {
        let id = unsafe { info.FileIdentity.cast::<Identity>().read_unaligned() };
        if !rename
            .Flags
            .contains(CF_CALLBACK_RENAME_FLAG_TARGET_IN_SCOPE)
        {
            leaving = Some((ctx, id));
        } else if !rename.TargetPath.is_null()
            && let Ok(target) = unsafe { rename.TargetPath.to_string() }
            && let Some(relative) = target
                .replace('\\', "/")
                .to_lowercase()
                .strip_prefix(&ctx.volume_path)
                .and_then(|p| p.strip_prefix('/'))
            && let Ok(files) = ctx.files.lock()
            && files.contains_key(&id)
            && files
                .iter()
                .any(|(other, f)| *other != id && f.path.to_lowercase() == relative)
        {
            status = STATUS_CLOUD_FILE_ACCESS_DENIED;
        }
    }
    let op = CF_OPERATION_INFO {
        StructSize: size_of::<CF_OPERATION_INFO>() as u32,
        Type: CF_OPERATION_TYPE_ACK_RENAME,
        ConnectionKey: info.ConnectionKey,
        TransferKey: info.TransferKey,
        RequestKey: info.RequestKey,
        ..Default::default()
    };
    let ack = CF_OPERATION_PARAMETERS_0_6 {
        CompletionStatus: status,
        ..Default::default()
    };
    let mut params = CF_OPERATION_PARAMETERS {
        ParamSize: (offset_of!(CF_OPERATION_PARAMETERS, Anonymous) + size_of_val(&ack)) as u32,
        Anonymous: CF_OPERATION_PARAMETERS_0 { AckRename: ack },
    };
    if unsafe { CfExecute(&op, &mut params) }.is_ok()
        && let Some((ctx, id)) = leaving
        && let Ok(mut removed) = ctx.removed.lock()
    {
        removed.insert(id);
    }
}

// Eviction, directory scan misses and failed deletes never create requests.
unsafe extern "system" fn deleted(info: *const CF_CALLBACK_INFO, _: *const CF_CALLBACK_PARAMETERS) {
    let info = unsafe { &*info };
    if info.FileIdentityLength != 64 || info.FileIdentity.is_null() {
        return;
    }
    let id = unsafe { info.FileIdentity.cast::<Identity>().read_unaligned() };
    if let Some(ctx) = CONNECTIONS
        .lock()
        .ok()
        .and_then(|m| m.get(&(info.CallbackContext as usize))?.upgrade())
        && let Ok(mut removed) = ctx.removed.lock()
    {
        removed.insert(id);
    }
}

unsafe extern "system" fn fetch_data(
    info: *const CF_CALLBACK_INFO,
    params: *const CF_CALLBACK_PARAMETERS,
) {
    // Copy callback-owned fields before returning to cldflt.
    let (info, range) = unsafe { (&*info, (*params).Anonymous.FetchData) };
    let mut req = Request {
        key: info.ConnectionKey,
        transfer: info.TransferKey,
        request: info.RequestKey,
        offset: range.RequiredFileOffset,
        length: range.RequiredLength,
    };
    let Some(ctx) = CONNECTIONS
        .lock()
        .ok()
        .and_then(|map| map.get(&(info.CallbackContext as usize))?.upgrade())
    else {
        let _ = req.send(None);
        return;
    };
    if info.FileIdentityLength != 64 || info.FileIdentity.is_null() {
        let _ = req.send(None);
        return;
    }
    let id = unsafe { info.FileIdentity.cast::<Identity>().read_unaligned() };
    ctx.runtime.clone().spawn_blocking(move || {
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| req.fetch(&ctx, id)))
            .unwrap_or_else(|_| Err("读取云文件失败".into()));
        if result.is_err() {
            let _ = req.send(None);
        }
        *ctx.error.lock().unwrap() = result.err();
    });
}

// A directory change wakes the next scheduler tick for Explorer pin/unpin.
// Keep a periodic reconciliation as a fallback for dropped notifications.
struct Watch(isize);
impl Watch {
    fn new(path: &HSTRING, working_tree: bool) -> Option<Self> {
        // SQLite journals in .RustSync change on every sync. FolderReplica
        // already detects file writes and names in a normal working tree.
        let mut events = FILE_NOTIFY_CHANGE_ATTRIBUTES;
        if !working_tree {
            events |= FILE_NOTIFY_CHANGE_LAST_WRITE
                | FILE_NOTIFY_CHANGE_SIZE
                | FILE_NOTIFY_CHANGE_FILE_NAME
                | FILE_NOTIFY_CHANGE_DIR_NAME;
        }
        unsafe { FindFirstChangeNotificationW(path, true, events) }
            .ok()
            .map(|h| Self(h.0 as isize))
    }
    fn changed(&self) -> bool {
        let handle = HANDLE(self.0 as *mut _);
        unsafe {
            if WaitForSingleObject(handle, 0) == WAIT_TIMEOUT {
                return false;
            }
            let _ = FindNextChangeNotification(handle);
        }
        true
    }
}
impl Drop for Watch {
    fn drop(&mut self) {
        unsafe {
            let _ = FindCloseChangeNotification(HANDLE(self.0 as *mut _));
        }
    }
}

// Windows requires disconnect before unregister. Serialize that interval
// with registration/connection in other RustSync processes for the same ID.
// Acquire and release on the same blocking thread, never across an await.
struct RootChange(HANDLE);
impl RootChange {
    fn acquire(id: &HSTRING) -> Result<Self> {
        Self::acquire_for(id, 5000)
    }
    fn acquire_for(id: &HSTRING, timeout_ms: u32) -> Result<Self> {
        let name = HSTRING::from(format!(
            r"Global\RustSync.RootChange.{}",
            id.to_string_lossy()
        ));
        let handle = unsafe { CreateMutexW(None, false, &name) }.map_err(message)?;
        match unsafe { WaitForSingleObject(handle, timeout_ms) } {
            WAIT_OBJECT_0 | WAIT_ABANDONED => Ok(Self(handle)),
            _ => {
                unsafe {
                    let _ = CloseHandle(handle);
                }
                Err("其他实例正在更改同步根，请稍后重试".into())
            }
        }
    }
}
impl Drop for RootChange {
    fn drop(&mut self) {
        unsafe {
            let _ = ReleaseMutex(self.0);
            let _ = CloseHandle(self.0);
        }
    }
}

pub struct Connection {
    watch: Option<Watch>,
    last_check: Mutex<Option<std::time::Instant>>,

    root: PathBuf,
    key: CF_CONNECTION_KEY,
    token: usize,
    ctx: Arc<Context>,
}
impl Drop for Connection {
    fn drop(&mut self) {
        CONNECTIONS.lock().unwrap().remove(&self.token);
        unsafe {
            let _ = CfDisconnectSyncRoot(self.key);
        }
    }
}

impl Connection {
    #[cfg(test)]
    fn connect(repo: &Arc<Repository>, root: PathBuf, new: bool) -> Result<Self> {
        Self::connect_inner(repo, root, new, &mut false)
    }
    fn connect_inner(
        repo: &Arc<Repository>,
        root: PathBuf,
        new: bool,
        registered: &mut bool,
    ) -> Result<Self> {
        let _apt = Apartment::enter()?;
        let name = repo
            .folder
            .directory
            .file_name()
            .unwrap_or_default()
            .to_string_lossy();
        let path = shell_path(&root)?;
        let working_tree = root == repo.folder.directory;
        if working_tree
            && (new
                || repo.folder.storage_kind().map_err(message)? != Some(StorageKind::Files)
                || repo.folder.pending_storage().map_err(message)?.is_some())
        {
            return Err("工作目录仅限普通文件仓库自动连接".into());
        }
        let _change = RootChange::acquire(&root_id(&root)?)?;
        let created = register_policy(
            &root,
            &name,
            new,
            StorageProviderHydrationPolicy::Partial,
            working_tree,
        )?;
        *registered = created;
        #[cfg(test)]
        if created {
            repo.cloud.test_roots.track(&root)?;
        }
        let token = NEXT.fetch_add(1, Ordering::Relaxed);
        let ctx = Arc::new(Context {
            working_tree,
            volume_path: path.to_string_lossy()[2..]
                .replace('\\', "/")
                .to_lowercase(),
            hydrated: Default::default(),
            removed: Default::default(),
            bodies: Default::default(),
            repo: Arc::downgrade(repo),
            files: Default::default(),
            error: Default::default(),
            runtime: tokio::runtime::Handle::current(),
        });
        CONNECTIONS
            .lock()
            .unwrap()
            .insert(token, Arc::downgrade(&ctx));
        let mut table = [
            CF_CALLBACK_REGISTRATION {
                Type: CF_CALLBACK_TYPE_FETCH_DATA,
                Callback: Some(fetch_data),
            },
            CF_CALLBACK_REGISTRATION {
                Type: CF_CALLBACK_TYPE_NOTIFY_RENAME,
                Callback: Some(renaming),
            },
            CF_CALLBACK_REGISTRATION {
                Type: CF_CALLBACK_TYPE_NOTIFY_DELETE_COMPLETION,
                Callback: Some(deleted),
            },
            CF_CALLBACK_REGISTRATION {
                Type: CF_CALLBACK_TYPE_NONE,
                Callback: None,
            },
        ];
        if working_tree {
            // Ordinary files and editor saves use normal filesystem semantics.
            // Only block mounts need rename approval and delete tracking.
            table[1] = table[3];
        }
        let key = unsafe {
            CfConnectSyncRoot(
                &path,
                table.as_ptr(),
                Some(token as *const _),
                if working_tree {
                    CF_CONNECT_FLAG_BLOCK_SELF_IMPLICIT_HYDRATION
                } else {
                    CF_CONNECT_FLAG_NONE
                },
            )
        };
        match key {
            Ok(key) => {
                navigation::restore(repo, &root);
                Ok(Self {
                    watch: Watch::new(&path, working_tree),
                    last_check: Default::default(),
                    root,
                    key,
                    token,
                    ctx,
                })
            }
            Err(e) => {
                CONNECTIONS.lock().unwrap().remove(&token);
                // No successful connection means no authority to unregister.
                Err(message(e))
            }
        }
    }
}

fn identity(path: &str, hash: &str) -> Result<Identity> {
    let mut id = [0; 64];
    id[..32].copy_from_slice(blake3::hash(path.as_bytes()).as_bytes());
    id[32..].copy_from_slice(blake3::Hash::from_hex(hash).map_err(message)?.as_bytes());
    Ok(id)
}

fn metadata(file: &FileStatus) -> CF_FS_METADATA {
    let stamp = |ms: Option<u64>| {
        ms.and_then(|ms| i64::try_from(ms).ok())
            .and_then(|ms| ms.checked_mul(10_000)?.checked_add(116444736000000000))
            .unwrap_or(0)
    };
    CF_FS_METADATA {
        FileSize: file.size as i64,
        BasicInfo: FILE_BASIC_INFO {
            FileAttributes: FILE_ATTRIBUTE_READONLY.0,
            CreationTime: stamp(file.created_ms),
            LastWriteTime: stamp(file.modified_ms),
            ..Default::default()
        },
    }
}

struct Protected(HANDLE);
impl Drop for Protected {
    fn drop(&mut self) {
        unsafe { CfCloseHandle(self.0) }
    }
}
impl Protected {
    fn open(path: &Path, flags: CF_OPEN_FILE_FLAGS) -> Result<Self> {
        unsafe { CfOpenFileWithOplock(&HSTRING::from(path.as_os_str()), flags) }
            .map(Self)
            .map_err(message)
    }
    fn inspect(&self) -> Result<(Identity, CF_PLACEHOLDER_STANDARD_INFO)> {
        let (id, info) = self.details()?;
        if info.InSyncState != CF_IN_SYNC_STATE_IN_SYNC || info.ModifiedDataSize != 0 {
            return Err("文件已修改，保留本机内容".into());
        }
        Ok((id, info))
    }
    fn details(&self) -> Result<(Identity, CF_PLACEHOLDER_STANDARD_INFO)> {
        let mut buf = [0u64; 540];
        let mut len = 0;
        unsafe {
            CfGetPlaceholderInfo(
                self.0,
                CF_PLACEHOLDER_INFO_STANDARD,
                buf.as_mut_ptr().cast(),
                size_of_val(&buf) as u32,
                Some(&mut len),
            )
            .map_err(message)?;
            let info = buf.as_ptr().cast::<CF_PLACEHOLDER_STANDARD_INFO>().read();
            let start = offset_of!(CF_PLACEHOLDER_STANDARD_INFO, FileIdentity);
            if info.FileIdentityLength != 64 || (len as usize) < start + 64 {
                return Err("文件已修改或不属于此视图，保留原文件".into());
            }
            Ok((
                buf.as_ptr()
                    .cast::<u8>()
                    .add(start)
                    .cast::<Identity>()
                    .read_unaligned(),
                info,
            ))
        }
    }
    fn delete_online(&self, path: &str) -> Result<()> {
        let (id, state) = self.inspect()?;
        if id[..32] != blake3::hash(path.as_bytes()).as_bytes()[..]
            || state.PinState == CF_PIN_STATE_PINNED
            || state.OnDiskDataSize != 0
        {
            return Err("已保留本地副本，请先备份或释放空间".into());
        }
        let disposition = FILE_DISPOSITION_INFO_EX {
            Flags: FILE_DISPOSITION_INFO_EX_FLAGS(
                FILE_DISPOSITION_FLAG_DELETE.0 | FILE_DISPOSITION_FLAG_IGNORE_READONLY_ATTRIBUTE.0,
            ),
        };
        unsafe {
            SetFileInformationByHandle(
                CfGetWin32HandleFromProtectedHandle(self.0),
                FileDispositionInfoEx,
                (&raw const disposition).cast(),
                size_of_val(&disposition) as u32,
            )
        }
        .map_err(message)
    }
}

fn safe_parent(root: &Path, relative: &str) -> Result<PathBuf> {
    let mut dir = root.to_owned();
    let mut parts = relative.split('/').peekable();
    while let Some(part) = parts.next() {
        if part.is_empty()
            || part.ends_with(['.', ' '])
            || part.contains(['\\', ':', '*', '?', '"', '<', '>', '|'])
            || part.eq_ignore_ascii_case(".RustSync")
        {
            return Err("路径不适用于 Windows".into());
        }
        dir.push(part);
        if parts.peek().is_none() {
            break;
        }
        if !dir.try_exists().map_err(message)? {
            fs::create_dir(&dir).map_err(message)?
        }
        if dir.canonicalize().map_err(message)? != dir || !dir.is_dir() {
            return Err("目录已重定向".into());
        }
    }
    Ok(dir)
}

fn project(
    ctx: &Context,
    root: &Path,
    file: &FileStatus,
    id: &Identity,
    writable: bool,
) -> Result<()> {
    let path = safe_parent(root, &file.path)?;
    let mut meta = metadata(file);
    if writable || ctx.working_tree {
        meta.BasicInfo.FileAttributes = FILE_ATTRIBUTE_NORMAL.0;
    }
    let attrs = match fs::symlink_metadata(&path) {
        Ok(attrs) => attrs,
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(message(e)),
        Err(_) => {
            let name = HSTRING::from(path.file_name().ok_or("无效文件名")?);
            let mut item = CF_PLACEHOLDER_CREATE_INFO {
                RelativeFileName: PCWSTR(name.as_ptr()),
                FsMetadata: meta,
                FileIdentity: id.as_ptr().cast(),
                FileIdentityLength: id.len() as u32,
                Flags: CF_PLACEHOLDER_CREATE_FLAG_MARK_IN_SYNC,
                ..Default::default()
            };
            unsafe {
                CfCreatePlaceholders(
                    &HSTRING::from(path.parent().unwrap().as_os_str()),
                    std::slice::from_mut(&mut item),
                    CF_CREATE_FLAG_NONE,
                    None,
                )
            }
            .map_err(message)?;
            return item.Result.ok().map_err(message);
        }
    };
    if !attrs.is_file() || attrs.is_symlink() {
        return Err("路径冲突，保留原文件".into());
    }
    if ctx.working_tree && attrs.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 == 0 {
        if file.local {
            working::mark_verified(&path, file, id, false)?;
        }
        return Ok(());
    }
    if path.canonicalize().map_err(message)? != path {
        return Err("路径冲突，保留原文件".into());
    }
    let mut handle = Protected::open(&path, CF_OPEN_FILE_FLAG_NONE)?;
    let (old, state) = handle.details()?;
    let dirty = state.InSyncState != CF_IN_SYNC_STATE_IN_SYNC || state.ModifiedDataSize != 0;
    if ctx.working_tree && (dirty || old[..32] != id[..32]) {
        if attrs.len() > 0 && attrs.file_attributes() & FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS.0 != 0
        {
            if old != *id {
                return Err("文件版本已变化，已保留未完成的本地编辑".into());
            }
            unsafe { CfHydratePlaceholder(handle.0, 0, -1, CF_HYDRATE_FLAG_NONE, None) }
                .map_err(|e| format!("无法补齐已编辑的文件，保留本机修改 · {e}"))?;
        }
        drop(handle);
        if file.local {
            working::mark_verified(&path, file, id, true)?;
        }
        return Ok(());
    }
    if old[..32] != id[..32] || dirty {
        return Err("文件身份变化或有本地修改，保留本机内容".into());
    }
    let changed = old != *id;
    if ctx.working_tree
        && changed
        && attrs.file_attributes() & FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS.0 == 0
    {
        // The normal sync loop owns complete bodies, including concurrent edits.
        drop(handle);
        if file.local {
            working::mark_verified(&path, file, id, true)?;
        }
        return Ok(());
    }
    let pinned = state.PinState == CF_PIN_STATE_PINNED;
    // Hydrated bytes are a transient Windows cache for locally backed files.
    // Leave explicitly pinned files and remote-only data alone.
    let reclaim = if writable && file.local && !changed && !pinned && state.OnDiskDataSize > 0 {
        ctx.hydrated
            .lock()
            .unwrap()
            .entry(*id)
            .or_insert_with(std::time::Instant::now)
            .elapsed()
            >= Duration::from_secs(60)
    } else {
        ctx.hydrated.lock().unwrap().remove(id);
        false
    };
    // Never hold an exclusive oplock across a network download.
    let _staged = if changed && pinned {
        Some(ctx.verified(*id, file)?)
    } else {
        None
    };
    if changed
        || reclaim
        || (!ctx.working_tree
            && state.PinState == CF_PIN_STATE_UNPINNED
            && state.OnDiskDataSize > 0)
    {
        drop(handle);
        handle = Protected::open(&path, CF_OPEN_FILE_FLAG_EXCLUSIVE)?;
        let (current, now) = handle.inspect()?;
        if current != old || now.PinState != state.PinState {
            return Err("文件状态已改变，等待重试".into());
        }
    }
    if changed {
        // Windows rejects dehydration of pinned files. Obtain and verify the
        // replacement first so an offline peer cannot evict the old copy.
        if pinned {
            unsafe {
                CfSetPinState(
                    handle.0,
                    CF_PIN_STATE_UNSPECIFIED,
                    CF_SET_PIN_FLAG_NONE,
                    None,
                )
            }
            .map_err(message)?;
        }
        let result = unsafe {
            CfUpdatePlaceholder(
                handle.0,
                Some(&meta),
                Some(id.as_ptr().cast()),
                64,
                None,
                CF_UPDATE_FLAG_VERIFY_IN_SYNC
                    | CF_UPDATE_FLAG_MARK_IN_SYNC
                    | CF_UPDATE_FLAG_DEHYDRATE,
                None,
                None,
            )
        };
        if pinned {
            unsafe { CfSetPinState(handle.0, CF_PIN_STATE_PINNED, CF_SET_PIN_FLAG_NONE, None) }
                .map_err(message)?;
        }
        result.map_err(|e| format!("更新版本失败 {e}"))?;
    }
    if state.PinState == CF_PIN_STATE_PINNED
        && (changed || attrs.file_attributes() & FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS.0 != 0)
        && file.size > 0
    {
        unsafe { CfHydratePlaceholder(handle.0, 0, -1, CF_HYDRATE_FLAG_NONE, None) }
            .map_err(|e| format!("固定下载失败 {e}"))?;
    } else if reclaim
        || (!ctx.working_tree
            && state.PinState == CF_PIN_STATE_UNPINNED
            && state.OnDiskDataSize > 0
            && !changed)
    {
        ctx.repo
            .upgrade()
            .ok_or("仓库已关闭")?
            .folder
            .clear_cloud_range(&file.content_hash)
            .map_err(message)?;
        unsafe { CfDehydratePlaceholder(handle.0, 0, -1, CF_DEHYDRATE_FLAG_NONE, None) }
            .map_err(message)?;
    }
    Ok(())
}

fn prune_online(root: &Path, live: &std::collections::HashSet<&str>) -> Result<()> {
    let mut stack = vec![root.to_owned()];
    let mut error = None;
    while let Some(dir) = stack.pop() {
        if dir.canonicalize().map_err(message)? != dir {
            continue;
        }
        for item in fs::read_dir(&dir).map_err(message)? {
            let item = item.map_err(message)?;
            let meta = item.metadata().map_err(message)?;
            if meta.is_symlink() {
                continue;
            }
            let full = item.path();
            if meta.is_dir() {
                stack.push(full);
                continue;
            }
            if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 == 0 {
                continue;
            }
            let Some(relative) = full.strip_prefix(root).ok().and_then(Path::to_str) else {
                continue;
            };
            let relative = relative.replace('\\', "/");
            if live.contains(relative.as_str()) || !full.canonicalize().is_ok_and(|p| p == full) {
                continue;
            }
            let result = Protected::open(
                &full,
                CF_OPEN_FILE_FLAG_EXCLUSIVE | CF_OPEN_FILE_FLAG_DELETE_ACCESS,
            )
            .and_then(|h| h.delete_online(&relative));
            if let Err(e) = result {
                error.get_or_insert_with(|| format!("{relative} · {e}"));
            }
        }
    }
    error.map_or(Ok(()), Err)
}

impl Connection {
    fn retire_missing(&self, relative: &str) -> Result<()> {
        let path = self.root.join(relative);
        let attrs = match fs::symlink_metadata(&path) {
            Ok(attrs) => attrs,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(message(e)),
        };
        if !attrs.is_file() || attrs.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 == 0 {
            return Ok(());
        }
        if !path.starts_with(&self.root) || path.canonicalize().map_err(message)? != path {
            return Err("工作目录中的文件已重定向".into());
        }
        let h = Protected::open(
            &path,
            CF_OPEN_FILE_FLAG_EXCLUSIVE | CF_OPEN_FILE_FLAG_DELETE_ACCESS,
        )?;
        h.delete_online(relative)
    }

    fn refresh(&self, repo: &Repository) -> Result<usize> {
        let result = self.reconcile(repo);
        let status = if result.is_ok() {
            CF_PROVIDER_STATUS_IDLE
        } else {
            CF_PROVIDER_STATUS_ERROR
        };
        unsafe {
            let _ = CfUpdateSyncProviderStatus(self.key, status);
        }
        if result.is_err() {
            *self.last_check.lock().unwrap() = None;
        }
        result
    }
    fn reconcile(&self, repo: &Repository) -> Result<usize> {
        if self.root.canonicalize().map_err(message)? != self.root {
            return Err("浏览目录已被重定向".into());
        }
        if repo.folder.pending_storage().map_err(message)?.is_some() {
            return Err("存储重建尚未完成，请在设置中继续".into());
        }
        let writable =
            repo.folder.storage_kind().map_err(message)? == Some(rustsync::StorageKind::Blocks);
        if self.ctx.working_tree && writable {
            return Err("仓库存储方式已变化，请重连".into());
        }
        let notified = self.watch.as_ref().is_none_or(Watch::changed)
            || !self.ctx.removed.lock().unwrap().is_empty();
        let last = *self.last_check.lock().unwrap();
        let due = notified || last.is_none_or(|t| t.elapsed() >= Duration::from_secs(60));
        if writable && due {
            self.flush_edits(repo, true)?;
        }
        let pending = if writable {
            self.observe_deletes(repo)?
        } else {
            self.ctx.removed.lock().unwrap().clear();
            BTreeMap::new()
        };
        if self.ctx.working_tree {
            working::exclude_metadata(&self.root).map_err(|e| format!(".RustSync · {e}"))?;
        }
        let Some(index) = repo.folder.cloud_index().map_err(message)? else {
            return Ok(0);
        };
        if !due
            && (!writable
                || repo
                    .folder
                    .projected_directories()
                    .map_err(message)?
                    .iter()
                    .map(|(p, (_, v))| (p, v))
                    .eq(index.directory_versions.iter()))
        {
            let files = self.ctx.files.lock().unwrap();
            if files.len() == index.files.len()
                && index.files.iter().all(|f| {
                    identity(&f.path, &f.content_hash).is_ok_and(|id| {
                        files.get(&id).is_some_and(|old| {
                            old.modified_ms == f.modified_ms
                                && old.local == f.local
                                && old.pinned == f.pinned
                        })
                    })
                })
            {
                return Ok(files.len());
            }
        }
        unsafe {
            let _ = CfUpdateSyncProviderStatus(self.key, CF_PROVIDER_STATUS_POPULATE_METADATA);
        }
        let mut entries = HashMap::new();
        for f in index.files {
            entries.insert(identity(&f.path, &f.content_hash)?, Arc::new(f));
        }
        let items: Vec<_> = entries.iter().map(|(k, v)| (*k, v.clone())).collect();
        self.ctx
            .hydrated
            .lock()
            .unwrap()
            .retain(|id, _| entries.contains_key(id));
        let previous = std::mem::replace(&mut *self.ctx.files.lock().unwrap(), entries);
        let mut error = None;
        let paths: std::collections::HashSet<_> =
            items.iter().map(|(_, f)| f.path.as_str()).collect();
        // Also reconcile deletions that happened before a disconnect or crash.
        // Only clean, online placeholders with matching path identities qualify.
        if !self.ctx.working_tree
            && let Err(e) = prune_online(&self.root, &paths)
        {
            error = Some(e)
        }
        let projected = if self.ctx.working_tree {
            for path in index.directory_versions.keys() {
                if let Err(e) = working::mark_directory(&self.root, path) {
                    error.get_or_insert_with(|| format!("{path} · {e}"));
                }
            }
            BTreeMap::new()
        } else {
            self.project_directories(repo, &index.directory_versions, &pending, writable)?
        };
        let mut bases = if self.ctx.working_tree {
            repo.folder.explorer_bases().map_err(message)?
        } else {
            BTreeMap::new()
        };
        // Never recursively walk the repository's .RustSync cache or touch
        // untracked reparse points. Visit only previously projected paths.
        bases.retain(|p, _| {
            if paths.contains(p.as_str()) {
                return true;
            }
            if let Err(e) = self.retire_missing(p) {
                error.get_or_insert_with(|| format!("{p} · {e}"));
                return true;
            }
            false
        });
        let full = self.ctx.working_tree
            && repo.folder.sync_mode().map_err(message)? == rustsync::SyncMode::Full;
        for (id, file) in &items {
            if pending.contains_key(&file.path) {
                continue;
            }
            // The shell may refresh before the filesystem watcher wakes the
            // sync job. Don't recreate a deleted resident file or its parents.
            if full && file.local && !self.root.join(&file.path).try_exists().map_err(message)? {
                continue;
            }
            if let Err(e) = project(&self.ctx, &self.root, file, id, writable) {
                error.get_or_insert_with(|| format!("{} · {e}", file.path));
            } else if self.ctx.working_tree {
                let path = self.root.join(&file.path);
                match self.sync_pin(repo, &path, file, id, previous.get(id).map(|v| v.pinned)) {
                    Ok(true) => {
                        bases.insert(file.path.clone(), file.content_hash.clone());
                    }
                    Ok(false) => {} // Keep the original ancestor of pending local edits.
                    Err(e) => {
                        error.get_or_insert_with(|| format!("{} · {e}", file.path));
                    }
                }
            }
        }
        if self.ctx.working_tree {
            repo.folder.update_explorer_bases(&bases).map_err(message)?;
        }
        *self.last_check.lock().unwrap() = Some(std::time::Instant::now());
        match error {
            Some(e) => Err(e),
            None => {
                if writable {
                    // Never approve changes against a tree the user could not see.
                    repo.folder
                        .remember_directories(projected)
                        .map_err(message)?;
                    repo.folder.finish_view_moves().map_err(message)?;
                }
                Ok(items
                    .iter()
                    .filter(|(_, f)| !pending.contains_key(&f.path))
                    .count())
            }
        }
    }
}

#[derive(Default)]
pub struct Service {
    navigation_error: Mutex<Option<String>>,
    pub(super) hidden: std::sync::atomic::AtomicBool,
    connection: Mutex<Option<Arc<Connection>>>,
    #[cfg(test)]
    test_roots: navigation::TestRoots,
    pub(super) gate: Arc<tokio::sync::Mutex<()>>,
    pub(super) status: Mutex<(usize, Option<String>)>,
}

pub fn overlap(a: &Path, b: &Path) -> bool {
    let norm = |p: &Path| {
        PathBuf::from(
            p.to_string_lossy()
                .trim_start_matches(r"\\?\")
                .to_lowercase(),
        )
    };
    let (a, b) = (norm(a), norm(b));
    a.starts_with(&b) || b.starts_with(&a)
}

// Only separate mounts are persisted. A Files root is derived from the
// canonical repository path even if registration failed on a previous launch.
fn root_for(
    kind: Option<StorageKind>,
    pending: Option<StorageKind>,
    work: &Path,
    saved: Option<PathBuf>,
) -> Option<PathBuf> {
    saved.or_else(|| {
        (kind == Some(StorageKind::Files) && pending.is_none()).then(|| work.to_owned())
    })
}

fn configured_root(repo: &Repository, saved: Option<PathBuf>) -> Result<Option<PathBuf>> {
    Ok(root_for(
        repo.folder.storage_kind().map_err(message)?,
        repo.folder.pending_storage().map_err(message)?,
        &repo.folder.directory,
        saved,
    ))
}

fn cleanup_pending(repo: &Repository, marked: bool) -> Result<bool> {
    Ok(marked
        && repo.folder.storage_kind().map_err(message)? == Some(StorageKind::Files)
        && repo.folder.pending_storage().map_err(message)?.is_none())
}

pub(super) async fn restore_saved_root(
    repo: &Arc<Repository>,
    saved: Option<PathBuf>,
    marked: bool,
) -> Result<()> {
    // Do not silently re-register a retired mount after a crash between
    // successful Windows removal and the final preferences transaction.
    if saved.is_some() && cleanup_pending(repo, marked)? {
        return Err("存储已转换为普通文件，请在按需浏览中处理旧挂载，或仅解除本机配置".into());
    }
    restore_root(repo, saved).await
}

pub(super) async fn restore_root(repo: &Arc<Repository>, saved: Option<PathBuf>) -> Result<()> {
    let Some(root) = configured_root(repo, saved)? else {
        return Ok(());
    };
    let gate = repo.cloud.gate.lock().await;
    if repo.cloud.connection.lock().unwrap().is_none() {
        start(repo.clone(), root, false).await?;
    }
    drop(gate);
    schedule(repo);
    Ok(())
}

pub async fn start(repo: Arc<Repository>, root: PathBuf, new: bool) -> Result<()> {
    start_attempt(repo, root, new)
        .await
        .map_err(|(error, _)| error)
}

// A new registration must remain discoverable for retry if connection fails.
async fn start_attempt(
    repo: Arc<Repository>,
    root: PathBuf,
    new: bool,
) -> std::result::Result<(), (String, bool)> {
    let owner = repo.clone();
    let (result, registered) = tauri::async_runtime::spawn_blocking(move || {
        let mut registered = false;
        let result = (|| -> Result<()> {
            if !root.is_dir() || root.canonicalize().map_err(message)? != root {
                return Err("请选择未重定向的本地目录".into());
            }
            if new && fs::read_dir(&root).map_err(message)?.next().is_some() {
                return Err("请使用独立的空目录，原有文件不会迁移。".into());
            }
            let conn = Connection::connect_inner(&repo, root, new, &mut registered)?;
            *repo.cloud.connection.lock().unwrap() = Some(Arc::new(conn));
            Ok(())
        })();
        (result, registered)
    })
    .await
    .map_err(|e| (message(e), true))?;
    *owner.cloud.status.lock().unwrap() = (0, result.as_ref().err().cloned());
    result.map_err(|e| (e, registered))
}

pub(super) fn resume(repo: &Arc<Repository>) {
    if let Some(conn) = repo.cloud.connection.lock().unwrap().as_ref() {
        *conn.last_check.lock().unwrap() = None;
        *conn.ctx.error.lock().unwrap() = None;
    }
    schedule(repo);
}

pub fn schedule(repo: &Arc<Repository>) {
    let Ok(guard) = repo.cloud.gate.clone().try_lock_owned() else {
        return;
    };
    if repo.paused() {
        return;
    }
    let Some(conn) = repo.cloud.connection.lock().unwrap().clone() else {
        return;
    };
    let repo = repo.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let _guard = guard;
        // Policy changes use the opposite lock order during a rebuild. Skip
        // this tick instead of racing the user's pin selection or waiting.
        let Ok(_policy) = repo.policy_changes.try_lock() else {
            return;
        };
        let result = conn.refresh(&repo);
        let mut status = repo.cloud.status.lock().unwrap();
        match result {
            Ok(count) => *status = (count, None),
            Err(e) => status.1 = Some(e),
        }
    });
}

pub(super) fn validate_root(desktop: &Desktop, dir: &Path, work: &Path) -> Result<()> {
    desktop.check_overlap(dir)?;
    if overlap(dir, work) || overlap(dir, desktop.settings_path.parent().unwrap()) {
        return Err("挂载目录与存储目录、应用数据目录不能重叠".into());
    }
    if fs::read_dir(dir).map_err(message)?.next().is_some() {
        return Err("挂载目录必须是独立的本地空目录".into());
    }
    Ok(())
}
async fn attach(
    desktop: &Desktop,
    repo: &Arc<Repository>,
    id: &str,
    directory: PathBuf,
) -> Result<PathBuf> {
    let dir = directory.canonicalize().map_err(message)?;
    validate_root(desktop, &dir, &repo.config.directory)?;
    if overlap(&dir, desktop.settings_path.parent().unwrap())
        || desktop
            .preferences
            .lock()
            .unwrap()
            .repositories
            .values()
            .any(|r| overlap(&dir, &r.directory))
    {
        return Err("浏览目录不能与仓库或应用数据目录重叠".into());
    }
    desktop.save(|prefs| {
        prefs.cloud_roots.insert(id.to_owned(), dir.clone());
    })?;
    if let Err((e, registered)) = start_attempt(repo.clone(), dir.clone(), true).await {
        if registered {
            return Err(format!("已保留浏览目录配置，请重连或仅解除本机配置 · {e}"));
        }
        desktop.save(|prefs| {
            prefs.cloud_roots.remove(id);
        })?;
        return Err(e);
    }
    Ok(dir)
}
async fn detach(desktop: &Desktop, repo: &Arc<Repository>, id: &str, dir: PathBuf) -> Result<()> {
    unregister(repo, &dir).await?;
    clear_mount(desktop, repo, id)
        .map_err(|e| format!("已注销目录，但配置保存失败，请仅解除本机配置 · {e}"))
}

fn clear_mount(desktop: &Desktop, repo: &Repository, id: &str) -> Result<()> {
    desktop.save(|prefs| {
        prefs.mount_cleanup.remove(id);
        prefs.cloud_roots.remove(id);
    })?;
    *repo.cloud.status.lock().unwrap() = Default::default();
    Ok(())
}

// cloud.gate serializes local operations. A saved path alone never authorizes removal.
async fn unregister(repo: &Arc<Repository>, dir: &Path) -> Result<()> {
    let owner = repo.clone();
    let path = dir.to_owned();
    tauri::async_runtime::spawn_blocking(move || -> Result<()> {
        let _apt = Apartment::enter()?;
        let key = root_id(&path)?;
        let _change = RootChange::acquire(&key)?;
        let conn = {
            let mut slot = owner.cloud.connection.lock().unwrap();
            let conn = slot
                .as_ref()
                .ok_or("本实例未连接该同步根，请先重连再关闭")?;
            if conn.root != path {
                return Err("连接目录与待注销目录不一致".into());
            }
            if Arc::strong_count(conn) != 1 {
                return Err("同步根仍在使用，请稍后重试".into());
            }
            slot.take()
        };
        drop(conn);
        navigation::unregister_locked(&key, &path)
    })
    .await
    .map_err(message)??;
    *repo.cloud.navigation_error.lock().unwrap() = None;
    #[cfg(test)]
    repo.cloud.test_roots.released(dir)?;
    Ok(())
}

async fn disconnect_files(repo: &Arc<Repository>) -> Result<()> {
    let folder = repo.folder.explorer_bases().map_err(message)?;
    let conn = repo.cloud.connection.lock().unwrap().clone();
    if let Some(conn) = conn {
        // Never unregister a foreign provider on a failed connection.
        if !conn.ctx.working_tree {
            return Err("请先关闭原独立浏览目录".into());
        }
        let check = conn.clone();
        tauri::async_runtime::spawn_blocking(move || -> Result<()> {
            for path in folder.keys() {
                let file = check.root.join(path);
                if !file.try_exists().map_err(message)? {
                    continue;
                }
                let attrs = fs::symlink_metadata(&file).map_err(message)?;
                if attrs.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0 {
                    Protected::open(&file, CF_OPEN_FILE_FLAG_NONE)?
                        .inspect()
                        .map_err(|e| format!("{path} · {e}，请先同步"))?;
                }
            }
            Ok(())
        })
        .await
        .map_err(message)??;
        drop(conn);
        let result = unregister(repo, &repo.folder.directory).await;
        if result.is_err() {
            *repo.cloud.status.lock().unwrap() = (0, result.as_ref().err().cloned());
        }
        result?;
    } else if !folder.is_empty() {
        return Err("请先重连云文件目录并完成同步，以便核对本机修改".into());
    }
    repo.folder
        .update_explorer_bases(&BTreeMap::new())
        .map_err(message)?;
    *repo.cloud.status.lock().unwrap() = Default::default();
    Ok(())
}

// remove_share holds the sync lock through removal of the repository.
pub(super) async fn stop(
    desktop: &Desktop,
    id: &str,
    repo: &Arc<Repository>,
    deleting: bool,
) -> Result<()> {
    let _gate = repo.cloud.gate.lock().await;
    let saved = desktop
        .preferences
        .lock()
        .unwrap()
        .cloud_roots
        .get(id)
        .cloned();
    if let Some(dir) = saved {
        if repo.cloud.connection.lock().unwrap().is_none() {
            if deleting {
                // A disconnected writable projection may have unimported edits.
                if dir.is_dir()
                    && repo.folder.storage_kind().map_err(message)? == Some(StorageKind::Blocks)
                {
                    return Err("请先重连挂载目录，保存本机编辑后再删除仓库".into());
                }
                return unregister_inactive(dir).await;
            }
            return Ok(());
        }
        flush_mount(repo, &dir).await?;
        return unregister(repo, &dir).await;
    }
    if repo.folder.storage_kind().map_err(message)? == Some(StorageKind::Blocks)
        || repo.folder.pending_storage().map_err(message)?.is_some()
    {
        return Ok(());
    }
    let disconnected = repo.cloud.connection.lock().unwrap().is_none();
    disconnect_files(repo).await?;
    if deleting && disconnected {
        unregister_inactive(repo.folder.directory.clone()).await?;
    }
    Ok(())
}

async fn unregister_inactive(root: PathBuf) -> Result<()> {
    tauri::async_runtime::spawn_blocking(move || {
        let _apt = Apartment::enter()?;
        navigation::unregister_saved(&root, None)
    })
    .await
    .map_err(message)?
}

// Caller holds the sync and projection locks. A failed import keeps the mount connected.
async fn flush_mount(repo: &Arc<Repository>, dir: &Path) -> Result<()> {
    if repo.folder.storage_kind().map_err(message)? != Some(StorageKind::Blocks) {
        return Ok(());
    }
    require_mount(repo, Some(dir), None)?;
    let owner = repo.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let conn = owner
            .cloud
            .connection
            .lock()
            .unwrap()
            .clone()
            .ok_or("挂载目录未连接")?;
        // Unregister removes online-only placeholders. Do not dehydrate the
        // edited copies we just imported when closing this mount.
        conn.flush_edits(&owner, false)?;
        conn.observe_deletes(&owner)?;
        Ok(())
    })
    .await
    .map_err(message)?
}

fn require_mount(
    repo: &Repository,
    root: Option<&Path>,
    pending: Option<StorageKind>,
) -> Result<()> {
    let conn = repo.cloud.connection.lock().unwrap();
    if !conn
        .as_ref()
        .is_some_and(|c| !c.ctx.working_tree && Some(c.root.as_path()) == root)
    {
        return Err(if pending.is_some() {
            "请先重连原挂载目录，再继续重建"
        } else {
            "请先重连挂载目录，以便保存本机修改"
        }
        .into());
    }
    Ok(())
}

pub(super) async fn switch(desktop: &Desktop, id: &str, target: StorageKind) -> Result<()> {
    let repo = desktop.repository(id).await?;
    let _sync = repo.sync.lock().await;
    let _policy = repo.policy_changes.lock().await;
    let gate = repo.cloud.gate.lock().await;
    repo.require_running()?;
    let current = repo.folder.storage_kind().map_err(message)?;
    let pending = repo.folder.pending_storage().map_err(message)?;
    if pending.is_some_and(|p| p != target) {
        return Err("请先完成上一次重建".into());
    }
    let root = desktop
        .preferences
        .lock()
        .unwrap()
        .cloud_roots
        .get(id)
        .cloned();
    if current == Some(StorageKind::Files)
        && pending.is_none()
        && desktop
            .preferences
            .lock()
            .unwrap()
            .mount_cleanup
            .contains(id)
    {
        return Err("存储已转换为普通文件，请先在按需浏览中处理旧挂载".into());
    }
    if current == Some(target) && pending.is_none() {
        return Ok(());
    }
    if target == StorageKind::Blocks && pending.is_none() {
        if root.is_some() {
            return Err("请先在仓库设置中关闭独立浏览目录".into());
        }
        if current == Some(StorageKind::Files) {
            disconnect_files(&repo).await?;
        }
    }
    let converting =
        root.is_some() && current == Some(StorageKind::Blocks) && target == StorageKind::Files;
    if converting {
        if pending.is_some() {
            require_mount(&repo, root.as_deref(), pending)?;
        } else if let Some(dir) = &root {
            flush_mount(&repo, dir).await?;
        }
        // Persist intent before the core commits Files. The kind and pending
        // flag distinguish an interrupted conversion from cleanup-only work.
        desktop.save(|prefs| {
            prefs.mount_cleanup.insert(id.to_owned());
        })?;
    }
    let source = repo.clone();
    let result = tauri::async_runtime::spawn_blocking(move || {
        source.folder.rebuild_storage(target).map_err(message)
    })
    .await
    .map_err(message)?;
    if let Err(e) = result {
        if cleanup_pending(&repo, converting)? {
            return Err(format!("存储已转换为普通文件，旧挂载清理未完成 · {e}"));
        }
        if target == StorageKind::Blocks
            && repo.folder.pending_storage().map_err(message)?.is_none()
        {
            drop(gate);
            let _ = restore_root(&repo, None).await;
        }
        return Err(e);
    }
    if converting && let Some(dir) = root {
        detach(desktop, &repo, id, dir).await.map_err(|e| {
            format!("存储已转换为普通文件，旧挂载清理未完成，请在按需浏览中处理 · {e}")
        })?;
    }
    drop(gate);
    drop(_policy);
    if target == StorageKind::Files {
        // Rebuilding succeeded even when this volume lacks Cloud Files.
        let _ = restore_root(&repo, None).await;
    } else {
        schedule(&repo);
    }
    Ok(())
}

pub(super) fn mounted(repo: &Repository) -> Result<Option<PathBuf>> {
    if repo.folder.storage_kind().map_err(message)? != Some(StorageKind::Blocks) {
        return Ok(None);
    }
    repo.cloud
        .connection
        .lock()
        .unwrap()
        .as_ref()
        .map(|conn| Some(conn.root.clone()))
        .ok_or_else(|| "分块仓库未挂载，请在仓库设置中选择挂载目录或重连".into())
}

#[derive(serde::Serialize)]
pub struct View {
    paused: bool,
    automatic: bool,
    cleanup_pending: bool,
    cache_bytes: u64,
    path: Option<String>,
    connected: bool,
    count: usize,
    error: Option<String>,
    busy: bool,
}

#[tauri::command]
pub async fn resolve_explorer_deletes(
    desktop: tauri::State<'_, Desktop>,
    id: String,
    expected: BTreeMap<String, String>,
    delete: bool,
) -> Result<()> {
    let repo = desktop.repository(&id).await?;
    let _sync = repo.mutation_guard().await?;
    let _policy = repo.policy_changes.lock().await;
    let gate = repo.cloud.gate.lock().await;
    let conn = repo
        .cloud
        .connection
        .lock()
        .unwrap()
        .clone()
        .ok_or("请先重连挂载目录")?;
    if conn.root.canonicalize().map_err(message)? != conn.root {
        return Err("挂载目录已被重定向".into());
    }
    let result = repo
        .folder
        .resolve_view_deletes(&conn.root, &expected, delete)
        .await
        .map_err(message);
    *conn.last_check.lock().unwrap() = None;
    drop(gate);
    schedule(&repo);
    result
}

#[tauri::command]
pub async fn explorer_view(
    desktop: tauri::State<'_, Desktop>,
    id: String,
    action: String,
    directory: Option<PathBuf>,
) -> Result<View> {
    handle_action(&desktop, id, action, directory).await
}

async fn handle_action(
    desktop: &Desktop,
    id: String,
    action: String,
    directory: Option<PathBuf>,
) -> Result<View> {
    let _change = desktop.folder_changes.lock().await;
    let repo = desktop.repository(&id).await?;
    let saved = desktop
        .preferences
        .lock()
        .unwrap()
        .cloud_roots
        .get(&id)
        .cloned();
    let mut root = configured_root(&repo, saved)?;
    match action.as_str() {
        "enable" if root.is_none() => {
            let dir = attach(desktop, &repo, &id, directory.ok_or("请选择浏览目录")?).await?;
            root = Some(dir);
            schedule(&repo);
        }
        "disable" | "forget" => {
            let _sync = repo.sync.lock().await;
            let dir = root.clone().ok_or("未启用按需浏览")?;
            let _guard = repo
                .cloud
                .gate
                .try_lock()
                .map_err(|_| "正在更新文件，请稍后重试")?;
            if dir == repo.folder.directory {
                return Err("普通文件仓库自动连接工作目录".into());
            }
            if repo.folder.pending_storage().map_err(message)?.is_some() {
                return Err("请先完成存储重建".into());
            }
            if action == "forget" {
                if repo.cloud.connection.lock().unwrap().is_some() {
                    return Err("目录已连接，请重新确认关闭操作".into());
                }
                clear_mount(desktop, &repo, &id)?;
            } else {
                flush_mount(&repo, &dir).await?;
                detach(desktop, &repo, &id, dir).await?;
            }
            drop(_guard);
            root = configured_root(&repo, None)?;
            restore_root(&repo, None).await?;
        }
        "refresh" => {
            repo.require_running()?;
            let gate = repo.cloud.gate.lock().await;
            if repo.cloud.connection.lock().unwrap().is_none() {
                start(repo.clone(), root.clone().ok_or("未启用按需浏览")?, false).await?;
            } else if let Some(c) = repo.cloud.connection.lock().unwrap().as_ref() {
                navigation::restore(&repo, &c.root);
            }
            drop(gate);
            resume(&repo)
        }
        "open" => open::that(shell_path(root.as_ref().ok_or("未启用按需浏览")?)?.to_string_lossy())
            .map_err(message)?,
        "clear_cache" => {
            let repo = repo.clone();
            tauri::async_runtime::spawn_blocking(move || {
                repo.folder.clear_range_cache().map_err(message)
            })
            .await
            .map_err(message)??;
        }
        "status" => {}
        _ => return Err("操作无效，请刷新设置".into()),
    }
    let marked = desktop
        .preferences
        .lock()
        .unwrap()
        .mount_cleanup
        .contains(&id);
    let cleanup_pending = cleanup_pending(&repo, marked)?;
    let connection = repo.cloud.connection.lock().unwrap();
    let (count, error) = repo.cloud.status.lock().unwrap().clone();
    Ok(View {
        cleanup_pending,
        paused: repo.paused(),
        automatic: root.as_ref() == Some(&repo.folder.directory),
        cache_bytes: repo.folder.range_cache_size(),
        path: root.map(|p| p.to_string_lossy().trim_start_matches(r"\\?\").to_string()),
        connected: connection.is_some(),
        count,
        error: error.or_else(|| connection.as_ref()?.ctx.error.lock().unwrap().clone()),
        busy: repo.cloud.gate.try_lock().is_err(),
    })
}

#[cfg(test)]
mod tests;
