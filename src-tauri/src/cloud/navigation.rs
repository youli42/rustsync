use super::*;
use windows::Win32::UI::Shell::{SHCNE_UPDATEDIR, SHCNF_IDLIST, SHChangeNotify};
use windows_registry::CURRENT_USER;

const NAMESPACE: &str = r"Software\Microsoft\Windows\CurrentVersion\Explorer\Desktop\NameSpace";
const PIN: &str = "System.IsPinnedToNameSpaceTree";

struct Entry {
    class: String,
    path: PathBuf,
    visible: bool,
}

fn entries() -> Result<BTreeMap<String, Entry>> {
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
        let class = format!(r"Software\Classes\CLSID\{guid}");
        // Explorer can remove a class while enumerating the namespace.
        let key = match CURRENT_USER.open(&class) {
            Ok(key) => key,
            Err(e) if e.code().0 == ERROR_FILE_NOT_FOUND.to_hresult().0 => continue,
            Err(e) => return Err(message(e)),
        };
        let path = key
            .open(r"Instance\InitPropertyBag")
            .and_then(|k| k.get_string("TargetFolderPath"))
            .map_err(message)?;
        let visible = key.get_u32(PIN).map_err(message)? != 0;
        result.insert(
            id,
            Entry {
                class,
                path: path.into(),
                visible,
            },
        );
    }
    Ok(result)
}

impl Entry {
    fn set(&self, visible: bool) -> Result<()> {
        if self.visible != visible {
            CURRENT_USER
                .options()
                .write()
                .open(&self.class)
                .and_then(|key| key.set_u32(PIN, visible.into()))
                .map_err(message)?;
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

pub(super) fn restore(root: &Path, hidden: bool) -> Result<()> {
    let id = root_id(root)?.to_string_lossy();
    if let Some(entry) = entries()?.get(&id) {
        entry.set(!hidden)?;
    }
    Ok(())
}

#[derive(serde::Serialize)]
pub struct Row {
    id: String,
    path: PathBuf,
    visible: bool,
    unmanaged: bool,
}

#[tauri::command]
pub async fn navigation_entries(desktop: tauri::State<'_, Desktop>) -> Result<Vec<Row>> {
    let _change = desktop.folder_changes.lock().await;
    let mut other = entries()?;
    let prefs = desktop.preferences.lock().unwrap();
    let mut rows = Vec::new();
    for (id, config) in &prefs.repositories {
        let path = prefs.cloud_roots.get(id).unwrap_or(&config.directory);
        let entry = other.remove(&root_id(path)?.to_string_lossy());
        rows.push(Row {
            id: id.clone(),
            path: path.clone(),
            visible: entry.map_or_else(|| !prefs.hidden_roots.contains(id), |e| e.visible),
            unmanaged: false,
        });
    }
    rows.extend(other.into_iter().map(|(id, entry)| Row {
        id,
        path: entry.path,
        visible: entry.visible,
        unmanaged: true,
    }));
    Ok(rows)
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

    // Only accept identifiers found in this user's RustSync namespace. Never
    // accept a registry path from the webview or unregister a disconnected root.
    let path = {
        let prefs = desktop.preferences.lock().unwrap();
        prefs
            .repositories
            .get(&id)
            .map(|c| prefs.cloud_roots.get(&id).unwrap_or(&c.directory).clone())
    };
    let Some(path) = path else {
        return entries()?
            .remove(&id)
            .ok_or("导航栏入口已失效")?
            .set(visible);
    };
    let repo = desktop.repository(&id).await?;
    let _gate = repo.cloud.gate.lock().await;
    let entry = entries()?.remove(&root_id(&path)?.to_string_lossy());
    if let Some(entry) = &entry {
        entry.set(visible)?;
    }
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
            Entry { visible, ..entry }.set(previous)?;
        }
        return Err(error);
    }
    repo.cloud.hidden.store(!visible, Ordering::Relaxed);
    Ok(())
}

// Keep registrations through reconnects within one test, then release only
// roots created by this test after Service has dropped its connection.
#[cfg(test)]
#[derive(Default)]
pub(super) struct TestRoots(Mutex<Vec<HSTRING>>);
#[cfg(test)]
impl TestRoots {
    pub(super) fn track(&self, path: &Path) -> Result<()> {
        self.0.lock().unwrap().push(root_id(path)?);
        Ok(())
    }
}
#[cfg(test)]
impl Drop for TestRoots {
    fn drop(&mut self) {
        let _apartment = Apartment::enter().ok();
        for id in self.0.get_mut().unwrap() {
            let _ = StorageProviderSyncRootManager::Unregister(id);
        }
    }
}

#[cfg(test)]
pub(super) fn pinned(id: &str) -> bool {
    entries().unwrap()[id].visible
}
