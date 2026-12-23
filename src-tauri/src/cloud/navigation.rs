use super::*;
use windows::Win32::UI::Shell::{SHCNE_UPDATEDIR, SHCNF_IDLIST, SHChangeNotify};
use windows_registry::CURRENT_USER;

const NAMESPACE: &str = r"Software\Microsoft\Windows\CurrentVersion\Explorer\Desktop\NameSpace";
const PIN: &str = "System.IsPinnedToNameSpaceTree";

#[derive(Debug, PartialEq)]
struct Entry {
    class: String,
    path: PathBuf,
    visible: bool,
}

type Entries = BTreeMap<String, Result<Entry>>;

fn valid_guid(guid: &str) -> bool {
    guid.len() == 38
        && guid.bytes().enumerate().all(|(i, c)| match i {
            0 => c == b'{',
            37 => c == b'}',
            9 | 14 | 19 | 24 => c == b'-',
            _ => c.is_ascii_hexdigit(),
        })
}

fn read_entry(guid: &str) -> Result<Entry> {
    if !valid_guid(guid) {
        return Err("无效的 CLSID".into());
    }
    let class = format!(r"Software\Classes\CLSID\{guid}");
    let key = CURRENT_USER.open(&class).map_err(message)?;
    read_class(&key, class)
}

fn read_class(key: &windows_registry::Key, class: String) -> Result<Entry> {
    let path = key
        .open(r"Instance\InitPropertyBag")
        .and_then(|k| k.get_string("TargetFolderPath"))
        .map_err(message)?;
    let pin = key.get_value(PIN).map_err(message)?;
    if pin.ty() != windows_registry::Type::U32 {
        return Err("PIN 类型错误".into());
    }
    let visible = match u32::try_from(pin).map_err(message)? {
        0 => false,
        1 => true,
        _ => return Err("PIN 值错误".into()),
    };
    Ok(Entry {
        class,
        path: path.into(),
        visible,
    })
}

fn insert(entries: &mut Entries, id: String, entry: Result<Entry>) {
    entries
        .entry(id)
        .and_modify(|v| *v = Err("重复的同步根 ID".into()))
        .or_insert(entry);
}

fn entries() -> Result<Entries> {
    let prefix = format!("RustSync!{}!", user_sid().map_err(message)?);
    let ns = match CURRENT_USER.open(NAMESPACE) {
        Ok(ns) => ns,
        Err(e) if e.code().0 == ERROR_FILE_NOT_FOUND.to_hresult().0 => return Ok(BTreeMap::new()),
        Err(e) => return Err(message(e)),
    };
    let mut result = BTreeMap::new();
    for guid in ns.keys().map_err(message)? {
        let Ok(id) = ns.open(&guid).and_then(|k| k.get_string("")) else {
            continue;
        };
        if !id.starts_with(&prefix) {
            continue;
        }
        if blake3::Hash::from_hex(&id[prefix.len()..]).is_ok() {
            insert(&mut result, id, read_entry(&guid));
        }
    }
    Ok(result)
}

fn same_path(a: &Path, b: &Path) -> bool {
    let norm = |p: &Path| shell_path(p).map(|s| PathBuf::from(s.to_string_lossy().to_lowercase()));
    a.is_absolute() && b.is_absolute() && matches!((norm(a),norm(b)),(Ok(a),Ok(b)) if a==b)
}

fn checked(entry: Result<Entry>, root: &Path) -> Result<Entry> {
    let entry = entry?;
    if !same_path(&entry.path, root) {
        return Err("入口路径与同步根不一致".into());
    }
    Ok(entry)
}

fn target(root: &Path) -> Result<Entry> {
    checked(
        entries()?
            .remove(&root_id(root)?.to_string_lossy())
            .ok_or("导航栏入口尚不可用，请刷新重试")?,
        root,
    )
}

impl Entry {
    fn set(&self, root: &Path, visible: bool) -> Result<()> {
        if self.visible != visible {
            // Re-resolve the unique namespace mapping, then compare the path
            // and expected PIN on the very handle used to write (also for undo).
            let key = CURRENT_USER
                .options()
                .read()
                .write()
                .open(&self.class)
                .map_err(message)?;
            if target(root)? != *self || read_class(&key, self.class.clone())? != *self {
                return Err("导航栏入口或 PIN 已变化，请刷新后重试".into());
            }
            key.set_u32(PIN, visible.into()).map_err(message)?;
            // An empty PIDL identifies the virtual desktop. Refresh its children
            // so open Explorer trees re-read the pin without touching the folder.
            let desktop = 0u16;
            unsafe {
                SHChangeNotify(
                    SHCNE_UPDATEDIR,
                    SHCNF_IDLIST,
                    Some(std::ptr::from_ref(&desktop).cast()),
                    None,
                );
            }
        }
        Ok(())
    }
}

pub(super) fn restore(repo: &Repository, root: &Path) {
    let result = target(root).and_then(|e| e.set(root, !repo.cloud.hidden.load(Ordering::Relaxed)));
    *repo.cloud.navigation_error.lock().unwrap() = result.err();
}

#[derive(serde::Serialize)]
pub struct Row {
    id: String,
    path: PathBuf,
    visible: Option<bool>,
    preferred_visible: Option<bool>,
    error: Option<String>,
    unmanaged: bool,
    removable: bool,
    missing: bool,
}

#[tauri::command]
pub async fn navigation_entries(desktop: tauri::State<'_, Desktop>) -> Result<Vec<Row>> {
    let _change = desktop.folder_changes.lock().await;
    let mut other = entries()?;
    let repos = desktop.repositories.lock().await;
    let prefs = desktop.preferences.lock().unwrap();
    let mut rows = Vec::new();
    for (id, config) in &prefs.repositories {
        let path = prefs.cloud_roots.get(id).unwrap_or(&config.directory);
        let entry = other
            .remove(&root_id(path)?.to_string_lossy())
            .map(|e| checked(e, path))
            .transpose();
        let error = entry.as_ref().err().cloned().or_else(|| {
            repos
                .get(id)?
                .cloud
                .navigation_error
                .lock()
                .unwrap()
                .clone()
        });
        rows.push(Row {
            id: id.clone(),
            path: path.clone(),
            visible: entry.ok().flatten().map(|e| e.visible),
            preferred_visible: Some(!prefs.hidden_roots.contains(id)),
            error,
            unmanaged: false,
            removable: false,
            missing: false,
        });
    }
    let managed = managed_paths(&prefs);
    drop(prefs);
    drop(repos);
    rows.extend(other_rows(other, &managed)?);
    Ok(rows)
}

fn managed_paths(prefs: &crate::Preferences) -> Vec<PathBuf> {
    prefs
        .repositories
        .values()
        .map(|c| &c.directory)
        .chain(prefs.pending.values().map(|j| &j.directory))
        .chain(prefs.cloud_roots.values())
        .cloned()
        .collect()
}

// The shell namespace can outlive a missing folder. WinRT also knows about
// registrations for which Explorer has no usable navigation entry.
fn registrations() -> Result<BTreeMap<String, Result<PathBuf>>> {
    let prefix = format!("RustSync!{}!", user_sid().map_err(message)?);
    let mut result = BTreeMap::new();
    let roots = StorageProviderSyncRootManager::GetCurrentSyncRoots().map_err(message)?;
    for index in 0..roots.Size().map_err(message)? {
        let Ok(info) = roots.GetAt(index) else {
            continue;
        };
        let Ok(id) = info.Id() else { continue };
        let id = id.to_string_lossy();
        if id.starts_with(&prefix) {
            result.insert(
                id,
                info.Path()
                    .and_then(|p| p.Path())
                    .map(|p| PathBuf::from(p.to_os_string()))
                    .map_err(message),
            );
        }
    }
    Ok(result)
}

fn other_rows(mut other: Entries, managed: &[PathBuf]) -> Result<Vec<Row>> {
    let _apt = Apartment::enter()?;
    let mut roots = registrations()?;
    for path in managed {
        roots.remove(&root_id(path)?.to_string_lossy());
    }
    for (id, entry) in &other {
        roots
            .entry(id.clone())
            .or_insert_with(|| entry.as_ref().map(|e| e.path.clone()).map_err(Clone::clone));
    }
    Ok(roots
        .into_iter()
        .map(|(id, registered)| {
            let entry = other.remove(&id).transpose();
            let visible = entry
                .as_ref()
                .ok()
                .and_then(|e| e.as_ref().map(|e| e.visible));
            let path = registered
                .as_ref()
                .ok()
                .cloned()
                .or_else(|| entry.as_ref().ok()?.as_ref().map(|e| e.path.clone()))
                .unwrap_or_default();
            let status = entry.and_then(|e| {
                if let Some(e) = e {
                    checked(Ok(e), &path)?;
                }
                let root = other_root(&id, &path, managed)?;
                inspect_disconnected(&root)
            });
            Row {
                id,
                path,
                visible,
                preferred_visible: None,
                unmanaged: true,
                removable: status.is_ok(),
                missing: matches!(status, Ok(true)),
                error: status.err(),
            }
        })
        .collect())
}

// Explorer stores a display path, while older registrations may have used
// the canonical extended path to derive their ID. Neither needs to exist.
fn other_root(id: &str, path: &Path, managed: &[PathBuf]) -> Result<PathBuf> {
    let display = shell_path(path)?.to_string_lossy();
    if !path.is_absolute() || managed.iter().any(|p| overlap(p, path)) {
        return Err("请在当前仓库设置中调整导航栏入口".into());
    }
    for root in [
        PathBuf::from(&display),
        PathBuf::from(format!(r"\\?\{display}")),
    ] {
        if root_id(&root)?.to_string_lossy() == id {
            return Ok(root);
        }
    }
    Err("入口标识与目录不匹配，请刷新后重试".into())
}

fn provider_inactive(status: CF_SYNC_PROVIDER_STATUS) -> bool {
    matches!(
        status,
        CF_PROVIDER_STATUS_DISCONNECTED | CF_PROVIDER_STATUS_TERMINATED
    )
}

#[test]
fn only_disconnected_or_terminated_providers_allow_cleanup() {
    assert!(provider_inactive(CF_PROVIDER_STATUS_DISCONNECTED));
    assert!(provider_inactive(CF_PROVIDER_STATUS_TERMINATED));
    for status in [
        CF_PROVIDER_STATUS_IDLE,
        CF_PROVIDER_STATUS_POPULATE_METADATA,
        CF_PROVIDER_STATUS_ERROR,
        CF_SYNC_PROVIDER_STATUS(u32::MAX),
    ] {
        assert!(!provider_inactive(status));
    }
}

fn require_disconnected(root: &Path) -> Result<()> {
    let path = shell_path(root)?;
    let mut info = CF_SYNC_ROOT_PROVIDER_INFO::default();
    // SAFETY: the output buffer is a complete provider info structure.
    let result = unsafe {
        CfGetSyncRootInfoByPath(
            &path,
            CF_SYNC_ROOT_INFO_PROVIDER,
            std::ptr::from_mut(&mut info).cast(),
            size_of_val(&info) as u32,
            None,
        )
    };
    match result {
        Ok(()) if provider_inactive(info.ProviderStatus) => Ok(()),
        Ok(()) => Err("该入口仍在使用，请在连接它的 RustSync 实例中修改".into()),
        Err(e)
            if [
                ERROR_FILE_NOT_FOUND,
                ERROR_PATH_NOT_FOUND,
                ERROR_NOT_A_CLOUD_SYNC_ROOT,
                ERROR_CLOUD_FILE_NOT_UNDER_SYNC_ROOT,
                ERROR_NOT_A_CLOUD_FILE,
            ]
            .iter()
            .any(|code| code.to_hresult() == e.code()) =>
        {
            Ok(())
        }
        Err(e) => Err(format!("无法确认入口是否已断开：{e}")),
    }
}

// Only a genuinely missing folder qualifies for batch cleanup. An offline
// volume, inaccessible directory or redirected path cannot establish this.
fn inspect_disconnected(root: &Path) -> Result<bool> {
    let missing = match root.symlink_metadata() {
        Ok(meta) => {
            if !meta.is_dir()
                || meta.is_symlink()
                || !same_path(&root.canonicalize().map_err(message)?, root)
            {
                return Err("目录已重定向或类型已改变".into());
            }
            false
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let volume = root.ancestors().last().ok_or("无法确认存储盘")?;
            if !volume.is_dir() {
                return Err("存储盘离线，无法核实目录".into());
            }
            true
        }
        Err(e) => return Err(message(e)),
    };
    require_disconnected(root)?;
    if !missing {
        let marker = blake3::hash(root_id(root)?.to_string_lossy().as_bytes());
        if root_policy(&shell_path(root)?, &marker)?.is_none() {
            return Err("无法核实 RustSync 同步根身份".into());
        }
    }
    Ok(missing)
}

#[tauri::command]
pub async fn unregister_navigation(
    desktop: tauri::State<'_, Desktop>,
    id: String,
    path: PathBuf,
    missing: bool,
) -> Result<()> {
    let _change = desktop.folder_changes.lock().await;
    let managed = managed_paths(&desktop.preferences.lock().unwrap());
    tauri::async_runtime::spawn_blocking(move || {
        let _apt = Apartment::enter()?;
        let root = other_root(&id, &path, &managed)?;
        unregister_saved(&root, Some(missing))
    })
    .await
    .map_err(message)?
}

// Re-read ownership and state while holding the same cross-process lock
// used by registration. A stale UI result cannot authorize a different root.
pub(super) fn unregister_saved(root: &Path, expected_missing: Option<bool>) -> Result<()> {
    let key = root_id(root)?;
    let _guard = RootChange::acquire(&key)?;
    let id = key.to_string_lossy();
    let entry = entries()?
        .remove(&id)
        .map(|e| checked(e, root))
        .transpose()?;
    let registered = registrations()?.remove(&id);
    match registered {
        Some(Ok(path)) if !same_path(root, &path) => return Err("注册路径已变化，请刷新".into()),
        Some(Ok(_)) => (),
        _ if entry.is_some() => (),
        None if expected_missing.is_none() => return Ok(()),
        _ => return Err("未找到可核实的同步根，请刷新".into()),
    }
    let missing = inspect_disconnected(root)?;
    if expected_missing.is_some_and(|expected| expected != missing) {
        return Err("目录状态已变化，请刷新后重试".into());
    }
    unregister_locked(&key, root)
}

pub(super) fn unregister_locked(key: &HSTRING, root: &Path) -> Result<()> {
    require_disconnected(root)?;
    StorageProviderSyncRootManager::Unregister(key).map_err(message)
}

#[tauri::command]
pub async fn set_other_navigation(
    desktop: tauri::State<'_, Desktop>,
    id: String,
    path: PathBuf,
    visible: bool,
) -> Result<()> {
    let _change = desktop.folder_changes.lock().await;
    let managed = managed_paths(&desktop.preferences.lock().unwrap());
    tauri::async_runtime::spawn_blocking(move || update_other(&id, &path, &managed, visible))
        .await
        .map_err(message)?
}

fn update_other(id: &str, path: &Path, managed: &[PathBuf], visible: bool) -> Result<()> {
    let root = other_root(id, path, managed)?;
    let _guard = RootChange::acquire(&HSTRING::from(id))?;
    let entry = target(&root)?;
    require_disconnected(&root)?;
    // Only change the Explorer pin. Never unregister or touch placeholders.
    entry.set(&root, visible)
}

#[tauri::command]
pub async fn set_navigation(
    desktop: tauri::State<'_, Desktop>,
    id: String,
    visible: bool,
) -> Result<()> {
    update(&desktop, id, visible).await
}

pub(super) async fn update(desktop: &Desktop, id: String, visible: bool) -> Result<()> {
    let _change = desktop.folder_changes.lock().await;

    // Configuration authorizes preference changes. Only a live connection
    // authorizes a PIN change, even if the path has a matching registration.
    let path = {
        let prefs = desktop.preferences.lock().unwrap();
        prefs
            .repositories
            .get(&id)
            .map(|c| prefs.cloud_roots.get(&id).unwrap_or(&c.directory).clone())
    };
    let path = path.ok_or("仅可设置当前实例的仓库")?;
    let repo = desktop.repositories.lock().await.get(&id).cloned();
    let _gate = match &repo {
        Some(r) => Some(r.cloud.gate.lock().await),
        None => None,
    };
    let conn = repo
        .as_ref()
        .and_then(|r| r.cloud.connection.lock().unwrap().clone());
    let entry = if let Some(conn) = &conn {
        if !same_path(&path, &conn.root) {
            return Err("连接路径已变更".into());
        }
        let entry = target(&conn.root)?;
        entry.set(&conn.root, visible)?;
        Some(entry)
    } else {
        None
    };
    if let Err(error) = desktop.save(|prefs| {
        if visible {
            prefs.hidden_roots.remove(&id);
        } else {
            prefs.hidden_roots.insert(id);
        }
    }) {
        if let Some(entry) = entry
            && entry.visible != visible
        {
            let previous = entry.visible;
            return Err(rollback_error(
                error,
                Entry { visible, ..entry }.set(&path, previous),
            ));
        }
        return Err(error);
    }
    if let Some(repo) = &repo {
        repo.cloud.hidden.store(!visible, Ordering::Relaxed);
        *repo.cloud.navigation_error.lock().unwrap() = None;
    }
    Ok(())
}

fn rollback_error(error: String, result: Result<()>) -> String {
    match result {
        Ok(()) => error,
        Err(e) => format!("{error}；导航栏回滚失败 · {e}"),
    }
}

// Keep registrations through reconnects within one test, then release only
// roots created by this test after Service has dropped its connection.
#[cfg(test)]
#[derive(Default)]
pub(super) struct TestRoots(Mutex<BTreeMap<String, TrackedRoot>>);
#[cfg(test)]
#[derive(Default)]
struct TrackedRoot {
    path: PathBuf,
    class: String,
    unregistered: bool,
}

#[cfg(test)]
fn cleanup_all(
    roots: &mut BTreeMap<String, TrackedRoot>,
    mut unregister: impl FnMut(&str) -> Result<()>,
    mut verify: impl FnMut(&str, &TrackedRoot) -> Result<()>,
) -> Result<()> {
    let mut errors = Vec::new();
    roots.retain(|id, root| {
        if !root.unregistered {
            if let Err(e) = unregister(id) {
                errors.push(format!("{id} 注销失败 · {e}"));
                return true;
            }
            root.unregistered = true;
        }
        if let Err(e) = verify(id, root) {
            errors.push(format!("{id} 核验失败 · {e}"));
            return true;
        }
        false
    });
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors.join("\n"))
    }
}
#[cfg(test)]
impl TestRoots {
    pub(super) fn track(&self, path: &Path) -> Result<()> {
        let id = root_id(path)?.to_string_lossy();
        let mut roots = self.0.lock().unwrap();
        let tracked = roots.entry(id).or_default();
        tracked.path = path.to_owned();
        tracked.unregistered = false;
        tracked.class = target(path)?.class;
        Ok(())
    }
    pub(super) fn released(&self, path: &Path) -> Result<()> {
        let id = root_id(path)?.to_string_lossy();
        let mut roots = self.0.lock().unwrap();
        if let Some(root) = roots.get_mut(&id) {
            root.unregistered = true;
            verify_removed(&id, &root.path, &root.class)?;
            roots.remove(&id);
        }
        Ok(())
    }
    pub(super) fn finish(&self) -> Result<()> {
        let mut roots = self.0.lock().unwrap();
        if roots.is_empty() {
            return Ok(());
        }
        let _apt = Apartment::enter()?;
        cleanup_all(
            &mut roots,
            |id| StorageProviderSyncRootManager::Unregister(&HSTRING::from(id)).map_err(message),
            |id, root| verify_removed(id, &root.path, &root.class),
        )
    }
}
#[cfg(test)]
fn verify_removed(id: &str, path: &Path, class: &str) -> Result<()> {
    let path = shell_path(path)?;
    let mut info = [0u64; 1600];
    let mut last = None;
    let mut winrt = None;
    let guid = class
        .rsplit('\\')
        .next()
        .filter(|g| valid_guid(g))
        .ok_or("未捕获测试 CLSID")?;
    for _ in 0..40 {
        let absent = |key: &str| {
            CURRENT_USER
                .open(key)
                .is_err_and(|e| e.code().0 == ERROR_FILE_NOT_FOUND.to_hresult().0)
        };
        // WinRT caches registrations. Check the filesystem separately and
        // never treat access denied or a failed query as proof of removal.
        last = unsafe {
            CfGetSyncRootInfoByPath(
                &path,
                CF_SYNC_ROOT_INFO_STANDARD,
                info.as_mut_ptr().cast(),
                size_of_val(&info) as u32,
                None,
            )
        }
        .err()
        .map(|e| e.code());
        winrt = StorageProviderSyncRootManager::GetSyncRootInformationForId(&HSTRING::from(id))
            .err()
            .map(|e| e.code());
        if last == Some(ERROR_CLOUD_FILE_NOT_UNDER_SYNC_ROOT.to_hresult())
            && (winrt == Some(ERROR_NOT_FOUND.to_hresult())
                || winrt == Some(ERROR_FILE_NOT_FOUND.to_hresult()))
            && absent(class)
            && absent(&format!(r"{NAMESPACE}\{guid}"))
            && !entries()?.contains_key(id)
        {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    Err(format!(
        "测试同步根未清理 {id} {class} CFAPI {last:?} WinRT {winrt:?}"
    ))
}
#[cfg(test)]
impl Drop for TestRoots {
    fn drop(&mut self) {
        if let Err(e) = self.finish() {
            if std::thread::panicking() {
                eprintln!("{e}")
            } else {
                panic!("{e}")
            }
        }
    }
}

#[cfg(test)]
#[test]
#[ignore = "registers a temporary Windows Cloud Files sync root"]
fn disconnected_portable_pin_roundtrip() -> Result<()> {
    let _apt = Apartment::enter()?;
    let tmp = tempfile::tempdir().map_err(message)?;
    let dir = tmp.path().canonicalize().map_err(message)?;
    let roots = TestRoots::default();
    assert!(register_policy(
        &dir,
        "Portable test",
        true,
        StorageProviderHydrationPolicy::Partial,
        false
    )?);
    roots.track(&dir)?;
    let id = root_id(&dir)?.to_string_lossy();
    let path = target(&dir)?.path;
    // Query the filesystem directly: the WinRT registration list can lag.
    let root_file_id = || -> Result<i64> {
        let mut info = CF_SYNC_ROOT_BASIC_INFO::default();
        unsafe {
            CfGetSyncRootInfoByPath(
                &shell_path(&dir)?,
                CF_SYNC_ROOT_INFO_BASIC,
                std::ptr::from_mut(&mut info).cast(),
                size_of_val(&info) as u32,
                None,
            )
        }
        .map_err(message)?;
        Ok(info.SyncRootFileId)
    };
    let original = root_file_id()?;
    for visible in [false, true] {
        update_other(&id, &path, &[], visible)?;
        assert_eq!(target(&dir)?.visible, visible);
        assert_eq!(root_file_id()?, original);
    }
    roots.finish()
}

#[cfg(test)]
#[test]
fn stale_entry_requires_matching_identity_and_an_unmanaged_path() {
    let path = Path::new(r"C:\Temp\Portable");
    let extended = Path::new(r"\\?\C:\Temp\Portable");
    for root in [path, extended] {
        let id = root_id(root).unwrap().to_string_lossy();
        assert_eq!(other_root(&id, path, &[]).unwrap(), root);
        assert!(other_root(&id, Path::new(r"C:\Temp\Other"), &[]).is_err());
        assert!(other_root(&id, path, &[PathBuf::from(r"\\?\c:\temp\portable")]).is_err());
    }
}

#[cfg(test)]
#[test]
fn isolate_records_and_validate_targets() {
    let mut records = Entries::new();
    let entry = || {
        Ok(Entry {
            path: r"C:\Temp\Root".into(),
            class: String::new(),
            visible: true,
        })
    };
    insert(&mut records, "broken".into(), Err("missing PIN".into()));
    insert(&mut records, "good".into(), entry());
    assert!(
        checked(
            records.remove("good").unwrap(),
            Path::new(r"\\?\c:\temp\root")
        )
        .unwrap()
        .visible
    );
    assert!(checked(entry(), Path::new(r"C:\Temp\Other")).is_err());
    insert(&mut records, "broken".into(), entry());
    assert!(records["broken"].as_ref().unwrap_err().contains("重复"));
    assert!(!valid_guid("{bad}"));
    let error = rollback_error("save".into(), Err("rollback".into()));
    assert!(error.contains("save") && error.contains("rollback"));
}

#[cfg(test)]
pub(super) fn pinned(id: &str) -> bool {
    entries().unwrap()[id].as_ref().unwrap().visible
}

#[cfg(test)]
pub(super) fn damage_test_pin(path: &Path) -> windows_registry::Key {
    let entry = target(path).unwrap();
    let key = CURRENT_USER.options().write().open(entry.class).unwrap();
    key.set_string(PIN, "bad").unwrap();
    assert!(target(path).is_err());
    key
}

#[cfg(test)]
pub(super) fn check_stale_write(path: &Path) {
    let original = target(path).unwrap();
    assert!(!original.visible);
    let stale = Entry {
        visible: true,
        ..target(path).unwrap()
    };
    assert!(stale.set(path, false).is_err());
    let wrong = Entry {
        path: path.join("changed"),
        ..target(path).unwrap()
    };
    assert!(wrong.set(path, true).is_err());
    assert_eq!(target(path).unwrap(), original);
}

#[cfg(test)]
#[test]
fn cleanup_retries_only_unfinished_steps() {
    let mut roots =
        BTreeMap::from(["a", "b", "c"].map(|id| (id.to_owned(), TrackedRoot::default())));
    let error = cleanup_all(
        &mut roots,
        |id| {
            if id == "a" {
                Err("busy".into())
            } else {
                Ok(())
            }
        },
        |id, _| {
            if id == "b" {
                Err("remaining".into())
            } else {
                Ok(())
            }
        },
    )
    .unwrap_err();
    assert!(error.contains("busy") && error.contains("remaining"));
    assert_eq!(roots.len(), 2);
    assert!(!roots["a"].unregistered && roots["b"].unregistered);
    cleanup_all(
        &mut roots,
        |id| {
            assert_eq!(id, "a");
            Ok(())
        },
        |_, _| Ok(()),
    )
    .unwrap();
    assert!(roots.is_empty());
}

#[cfg(test)]
#[test]
#[ignore = "registers an isolated Windows sync root"]
fn unregister_hidden_root_preserves_local_files() -> Result<()> {
    let _apt = Apartment::enter()?;
    let tmp = tempfile::tempdir().map_err(message)?;
    let dir = tmp.path().canonicalize().map_err(message)?;
    let roots = TestRoots::default();
    assert!(register_policy(
        &dir,
        "cleanup",
        true,
        StorageProviderHydrationPolicy::Partial,
        false
    )?);
    roots.track(&dir)?;
    let id = root_id(&dir)?.to_string_lossy();
    let path = target(&dir)?.path;
    fs::write(dir.join("local"), b"keep").map_err(message)?;
    update_other(&id, &path, &[], false)?;
    let rows = other_rows(entries()?, &[])?;
    let row = rows.iter().find(|r| r.id == id).unwrap();
    assert!(row.removable && !row.missing, "{:?}", row.error);
    assert_eq!(row.visible, Some(false));
    assert!(unregister_saved(&dir, Some(true)).is_err());
    unregister_saved(&dir, Some(false))?;
    roots.released(&dir)?;
    assert_eq!(fs::read(dir.join("local")).unwrap(), b"keep");
    Ok(())
}

#[cfg(test)]
#[test]
#[ignore = "registers an isolated Windows sync root"]
fn unregister_missing_directory() -> Result<()> {
    let _apt = Apartment::enter()?;
    let tmp = tempfile::tempdir().map_err(message)?;
    let dir = tmp.path().canonicalize().map_err(message)?.join("missing");
    fs::create_dir(&dir).map_err(message)?;
    let roots = TestRoots::default();
    assert!(register_policy(
        &dir,
        "portable",
        true,
        StorageProviderHydrationPolicy::Partial,
        false
    )?);
    roots.track(&dir)?;
    let id = root_id(&dir)?.to_string_lossy();
    fs::remove_dir(&dir).map_err(message)?;
    let result = (|| {
        let rows = other_rows(entries()?, &[])?;
        let row = rows.iter().find(|r| r.id == id).ok_or("丢失注册记录")?;
        if !row.removable || !row.missing {
            return Err(format!("未识别失效目录 {:?}", row.error));
        }
        unregister_saved(&dir, Some(true))
    })();
    fs::create_dir(&dir).map_err(message)?;
    result?;
    roots.released(&dir)
}
