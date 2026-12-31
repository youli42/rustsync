//! Reader webviews use a separate, read-only command table. The main window
//! (including standalone Ink) keeps the regular file and plugin commands.
use super::*;
use rustsync::plugins::Registry;
use std::collections::{HashMap, HashSet};
use tauri::{
    WebviewWindow,
    ipc::{Invoke, InvokeBody},
};

const INK: &str = "example.ink-reader";

#[derive(Default)]
pub(crate) struct ReaderContexts(Mutex<HashMap<String, ReaderContext>>);

struct ReaderContext {
    target: Target,
    data: Arc<String>,
    files: HashSet<String>,
    session: Arc<()>,
    tokens: HashSet<String>,
}

impl Drop for ReaderContext {
    fn drop(&mut self) {
        self.close_grants();
    }
}

// Deserialize only the identity, skipping the potentially large page list.
#[derive(Deserialize, PartialEq)]
struct Target {
    repo: Repo,
    book: Work,
    mode: Mode,
}

#[derive(Deserialize, PartialEq)]
struct Repo {
    #[serde(rename = "backendId")]
    id: String,
}

#[derive(Deserialize, PartialEq)]
struct Work {
    key: Option<String>,
    shared: Option<Shared>,
    #[serde(rename = "inkTarget")]
    ink_target: Option<InkTarget>,
}

#[derive(Deserialize, PartialEq)]
#[serde(rename_all = "lowercase")]
enum InkTarget {
    Directory(String),
    Archive(String),
}

#[derive(Deserialize, PartialEq)]
struct Shared {
    id: String,
}

#[derive(Deserialize, PartialEq)]
#[serde(rename_all = "lowercase")]
enum Mode {
    Book,
    Ink,
}

impl Target {
    fn same_work(&self, other: &Self) -> bool {
        if self.repo != other.repo || self.mode != other.mode {
            return false;
        }
        match (&self.book.shared, &other.book.shared) {
            (Some(left), Some(right)) => {
                left == right && self.book.ink_target == other.book.ink_target
            }
            _ => self.book == other.book,
        }
    }

    fn check_live(&self, prefs: &Preferences) -> Result<(), String> {
        if !prefs.repositories.contains_key(&self.repo.id) {
            return Err("仓库已停止共享".into());
        }
        self.check(&prefs.plugins)
    }

    fn check(&self, registry: &Registry) -> Result<(), String> {
        if (self.mode == Mode::Ink) != self.book.ink_target.is_some() {
            return Err("阅读模式与章节不匹配".into());
        }
        if !registry.effective("org.rustsync.library", &self.repo.id) {
            return Err("此仓库未启用媒体库".into());
        }
        if self.mode == Mode::Ink
            && (registry.installed.contains_key(INK) || !registry.effective(INK, &self.repo.id))
        {
            return Err("此仓库未启用内置墨页".into());
        }
        Ok(())
    }
}

impl ReaderContext {
    fn close_grants(&mut self) {
        for token in self.tokens.drain() {
            plugin_close(token);
        }
    }

    // The physical window outlives individual documents. Keep its destruction
    // guard, but never let an in-flight archive grant cross a document change.
    fn refresh(&mut self, target: &Target, data: String) -> Result<bool, String> {
        if !self.target.same_work(target) {
            return Err("阅读窗口与作品不匹配".into());
        }
        if *self.data == data {
            return Ok(false);
        }
        let files = context_files(&data)?;
        self.close_grants();
        self.data = Arc::new(data);
        self.files = files;
        Ok(true)
    }

    fn permits(&self, command: &str, args: &serde_json::Value) -> bool {
        let same_repo = args["id"].as_str() == Some(&self.target.repo.id);
        let in_context = args["path"]
            .as_str()
            .is_some_and(|path| self.files.contains(path));
        let ink = self.target.mode == Mode::Ink;
        match command {
            "reader_context" => true,
            "reader_plugin" => ink,
            "reading_page" | "reader_verify" => !ink && same_repo && in_context,
            "preview_file" | "card_thumbnail" => same_repo && in_context,
            "plugin_open" => ink && same_repo && in_context && args["plugin"] == INK,
            "plugin_read" | "plugin_close" => {
                ink && args["token"]
                    .as_str()
                    .is_some_and(|t| self.tokens.contains(t))
            }
            _ => false,
        }
    }
}

fn context_files(data: &str) -> Result<HashSet<String>, String> {
    let value: serde_json::Value = serde_json::from_str(data).map_err(message)?;
    let pages = value["book"]["pages"]
        .as_array()
        .ok_or("阅读数据没有页面")?;
    let mut files = HashSet::new();
    for page in pages {
        if let Some(path) = page["file"]["path"].as_str() {
            files.insert(path.to_owned());
        }
        if let Some(arts) = page["arts"].as_array() {
            for art in arts {
                if let Some(path) = art["path"].as_str() {
                    files.insert(path.to_owned());
                }
            }
        }
    }
    if files.is_empty() {
        return Err("阅读数据没有可访问文件".into());
    }
    Ok(files)
}

impl ReaderContexts {
    fn remove_session(&self, label: &str, session: &Arc<()>) {
        if let Ok(mut map) = self.0.lock()
            && map
                .get(label)
                .is_some_and(|entry| Arc::ptr_eq(&entry.session, session))
        {
            map.remove(label);
        }
    }

    fn revoke(&self, registry: &Registry) -> Vec<String> {
        self.remove_matching(|target| target.check(registry).is_err())
    }

    fn remove_repo(&self, id: &str) -> Vec<String> {
        self.remove_matching(|target| target.repo.id == id)
    }

    fn remove_matching(&self, matches: impl Fn(&Target) -> bool) -> Vec<String> {
        let mut labels = Vec::new();
        self.0.lock().unwrap().retain(|label, context| {
            let keep = !matches(&context.target);
            if !keep {
                labels.push(label.clone());
            }
            keep
        });
        labels
    }
}

pub(crate) fn close_revoked(app: &tauri::AppHandle, registry: &Registry) {
    destroy_windows(app, app.state::<ReaderContexts>().revoke(registry));
}

pub(crate) fn close_repo(app: &tauri::AppHandle, id: &str) {
    destroy_windows(app, app.state::<ReaderContexts>().remove_repo(id));
}

fn destroy_windows(app: &tauri::AppHandle, labels: Vec<String>) {
    // Remove access and close grants before scheduling window destruction.
    // Never call the window API under the lock used by Destroyed.
    for label in labels {
        if let Some(window) = app.get_webview_window(&label) {
            // pagehide can run during destruction. Retire first so the old
            // document cannot persist a final position after its permission
            // has been revoked.
            let _ = window.eval("window.dispatchEvent(new Event('rustsync-reader-retire'));");
            let _ = window.destroy();
        }
    }
}

fn authorize_request(invoke: &Invoke<tauri::Wry>) -> Result<(), String> {
    let webview = invoke.message.webview_ref();
    let contexts = webview.state::<ReaderContexts>();
    let map = contexts.0.lock().map_err(message)?;
    let context = map.get(webview.label()).ok_or("阅读数据不可用")?;
    let desktop = webview.state::<Desktop>();
    context
        .target
        .check_live(&*desktop.preferences.lock().map_err(message)?)?;
    let InvokeBody::Json(args) = invoke.message.payload() else {
        return Err("无效的阅读请求".into());
    };
    if !context.permits(invoke.message.command(), args) {
        return Err("阅读窗口未获此操作权限".into());
    }
    Ok(())
}

pub(crate) fn handle(invoke: Invoke<tauri::Wry>) -> bool {
    if let Err(error) = authorize_request(&invoke) {
        invoke.resolver.reject(error);
        return true;
    }
    let dispatch: fn(tauri::ipc::Invoke<tauri::Wry>) -> bool = tauri::generate_handler![
        reader_context,
        reader_plugin,
        reader_verify,
        super::reading_page,
        crate::preview_file,
        crate::card_thumbnail,
        plugin_open_grant,
        crate::plugin_read,
        plugin_close_grant
    ];
    dispatch(invoke)
}

#[tauri::command]
fn reader_context(
    window: WebviewWindow,
    contexts: State<ReaderContexts>,
) -> Result<String, String> {
    let map = contexts.0.lock().map_err(message)?;
    Ok(map
        .get(window.label())
        .ok_or("阅读数据不可用")?
        .data
        .as_ref()
        .clone())
}

// Recheck the signed index after loading a page. A sync can replace the
// contents at the same path before the shelf is refreshed and reopened.
#[tauri::command]
async fn reader_verify(
    desktop: State<'_, Desktop>,
    id: String,
    path: String,
    expected: String,
) -> Result<(), String> {
    let repo = desktop.repository(&id).await?;
    async_runtime::spawn_blocking(move || {
        if repo
            .folder
            .indexed_hash(&path)
            .is_ok_and(|hash| hash == expected)
        {
            Ok(())
        } else {
            Err("作品已变化或不可用，请刷新媒体库并重新打开".into())
        }
    })
    .await
    .map_err(message)?
}

#[tauri::command]
fn reader_plugin(
    window: WebviewWindow,
    contexts: State<ReaderContexts>,
    desktop: State<Desktop>,
) -> Result<serde_json::Value, String> {
    let map = contexts.0.lock().map_err(message)?;
    let context = map.get(window.label()).ok_or("阅读数据不可用")?;
    let prefs = desktop.preferences.lock().map_err(message)?;
    bundled_reader(&prefs.plugins, &context.target.repo.id)
}

#[tauri::command(rename = "plugin_open")]
async fn plugin_open_grant(
    window: WebviewWindow,
    contexts: State<'_, ReaderContexts>,
    desktop: State<'_, Desktop>,
    plugin: String,
    id: String,
    path: String,
) -> Result<rustsync::plugin_io::Opened, String> {
    let document = contexts
        .0
        .lock()
        .map_err(message)?
        .get(window.label())
        .ok_or("阅读数据不可用")?
        .data
        .clone();
    let grant = crate::plugin_open(desktop, plugin, id, path).await?;
    let mut map = contexts.0.lock().map_err(message)?;
    if let Some(context) = map.get_mut(window.label())
        && Arc::ptr_eq(&context.data, &document)
    {
        context.tokens.insert(grant.token.clone());
        Ok(grant)
    } else {
        plugin_close(grant.token);
        Err("阅读窗口已关闭".into())
    }
}

#[tauri::command(rename = "plugin_close")]
fn plugin_close_grant(window: WebviewWindow, contexts: State<ReaderContexts>, token: String) {
    if let Some(context) = contexts.0.lock().unwrap().get_mut(window.label())
        && context.tokens.remove(&token)
    {
        plugin_close(token);
    }
}

#[tauri::command]
pub(crate) async fn open_reading_window(
    app: tauri::AppHandle,
    label: String,
    title: String,
    context: String,
) -> Result<(), String> {
    if !matches!(
        label.as_bytes().first(),
        Some(b'a'..=b'z') | Some(b'A'..=b'Z')
    ) || !label
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
        || label.len() > 64
        || !label.starts_with("reader-")
        || context.len() > 32_000_000
    {
        return Err("invalid reader window request".into());
    }
    let target: Target = serde_json::from_str(&context).map_err(message)?;
    let files = context_files(&context)?;
    let desktop = app.state::<Desktop>();
    let repository = desktop.repository(&target.repo.id).await?;
    let contexts = app.state::<ReaderContexts>();
    let existing = app.get_webview_window(&label);
    let session = Arc::new(());

    let refresh = {
        // Register against this incarnation only. Removal clears the session
        // under the same lock before another repository can reuse its ID.
        let _guard = desktop.folder_changes.lock().await;
        if !Arc::ptr_eq(&repository, &desktop.repository(&target.repo.id).await?) {
            return Err("仓库已重新加入，请刷新".into());
        }
        let mut map = contexts.0.lock().map_err(message)?;
        target.check_live(&*desktop.preferences.lock().map_err(message)?)?;
        if existing.is_some() {
            map.get_mut(&label)
                .ok_or("阅读窗口正在切换")?
                .refresh(&target, context)?
        } else {
            if map.contains_key(&label) {
                return Err("阅读窗口正在切换".into());
            }
            map.insert(
                label.clone(),
                ReaderContext {
                    target,
                    data: Arc::new(context),
                    files,
                    session: session.clone(),
                    tokens: Default::default(),
                },
            );
            false
        }
    };
    if let Some(window) = existing {
        if refresh {
            // Retire the old document before pagehide. No context data is
            // interpolated into JavaScript; the new page calls reader_context.
            if let Err(error) = window.eval(
                "window.dispatchEvent(new Event('rustsync-reader-retire')); location.reload();",
            ) {
                let _ = window.destroy();
                return Err(message(error));
            }
        }
        window.unminimize().map_err(message)?;
        window.set_title(&title).map_err(message)?;
        window.show().map_err(message)?;
        window.set_focus().map_err(message)?;
        return Ok(());
    }
    let window = tauri::WebviewWindowBuilder::new(
        &app,
        &label,
        tauri::WebviewUrl::App("builtins/library/reading.html".into()),
    )
    .title(title)
    .inner_size(1040.0, 760.0)
    .min_inner_size(640.0, 480.0)
    .build()
    .map_err(|err| {
        contexts.remove_session(&label, &session);
        message(err)
    })?;
    let handle = app.clone();
    let window_label = label.clone();
    let window_session = session.clone();
    window.on_window_event(move |event| {
        if matches!(event, tauri::WindowEvent::Destroyed) {
            handle
                .state::<ReaderContexts>()
                .remove_session(&window_label, &window_session);
        }
    });
    // Settings may have changed while the native window was being built.
    if !contexts
        .0
        .lock()
        .map_err(message)?
        .get(&label)
        .is_some_and(|entry| Arc::ptr_eq(&entry.session, &session))
    {
        let _ = window.destroy();
        return Err("阅读权限已失效".into());
    }
    window.set_focus().map_err(message)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustsync::{
        plugin_io,
        plugins::{Access, Request},
    };
    use serde_json::json;
    const LIBRARY: &str = "org.rustsync.library";

    fn set(registry: &mut Registry, plugin: &str, repo: Option<&str>, enabled: bool) {
        registry
            .apply(
                Request::Set {
                    plugin: plugin.into(),
                    repo: repo.map(String::from),
                    enabled: Some(enabled),
                    values: None,
                },
                &[],
            )
            .unwrap();
    }

    fn context(repo: &str, mode: &str) -> ReaderContext {
        let mut data = json!({"repo":{"backendId":repo},"book":{"key":"test","pages":[{"file":{"path":"test/a.jpg"}}]},"mode":mode});
        if mode == "ink" {
            data["book"]["inkTarget"] = json!({"directory":"test"});
        }
        let data = data.to_string();
        ReaderContext {
            target: serde_json::from_str(&data).unwrap(),
            data: Arc::new(data),
            files: ["test/a.jpg".into()].into_iter().collect(),
            session: Arc::new(()),
            tokens: Default::default(),
        }
    }

    #[test]
    fn refresh_replaces_changed_documents_but_keeps_the_window_session() {
        let mut window = context("A", "book");
        let session = window.session.clone();
        let target: Target = serde_json::from_str(&window.data).unwrap();
        let mut data: serde_json::Value = serde_json::from_str(&window.data).unwrap();
        let mut refresh = |value: &serde_json::Value| {
            let previous = window.data.clone();
            let json = value.to_string();
            assert!(window.refresh(&target, json.clone()).unwrap());
            assert!(!Arc::ptr_eq(&window.data, &previous));
            assert_eq!(*window.data, json);
            assert!(Arc::ptr_eq(&window.session, &session));
            let current = window.data.clone();
            assert!(!window.refresh(&target, json).unwrap());
            assert!(Arc::ptr_eq(&window.data, &current));
        };
        data["book"]["pages"][0]["file"]["contentHash"] = json!("old");
        refresh(&data);
        data["book"]["pages"][0]["file"]["contentHash"] = json!("new");
        refresh(&data);
        data["book"]["pages"]
            .as_array_mut()
            .unwrap()
            .push(json!({"file":{"path":"test/b.jpg"}}));
        refresh(&data);
        data["start"] = json!({"index":1,"page":0});
        refresh(&data);
        data["book"]["pages"].as_array_mut().unwrap().remove(0);
        data["start"]["index"] = json!(0);
        refresh(&data);
        let other = context("B", "book");
        assert!(
            window
                .refresh(&other.target, other.data.to_string())
                .is_err()
        );
        assert_eq!(*window.data, data.to_string());
    }

    #[test]
    fn shared_work_allows_path_refresh_but_rejects_another_work() {
        let data = json!({
            "repo": {"backendId": "A"},
            "book": {"key": "[\"小说\",\"old\"]", "shared": {"id": "work"},
                "pages": [{"file": {"path": "old/a.txt"}}]},
            "mode": "book"
        });
        let text = data.to_string();
        let target: Target = serde_json::from_str(&text).unwrap();
        let mut window = ReaderContext {
            target,
            data: Arc::new(text),
            files: ["old/a.txt".into()].into_iter().collect(),
            session: Arc::new(()),
            tokens: Default::default(),
        };
        let mut moved = data.clone();
        moved["book"]["key"] = json!("[\"小说\",\"new\"]");
        moved["book"]["pages"][0]["file"]["path"] = json!("new/a.txt");
        let moved_text = moved.to_string();
        let moved_target: Target = serde_json::from_value(moved).unwrap();
        assert!(window.refresh(&moved_target, moved_text).is_ok());

        let mut other = serde_json::from_str::<serde_json::Value>(window.data.as_ref()).unwrap();
        other["book"]["shared"]["id"] = json!("other-work");
        let other_target: Target = serde_json::from_value(other.clone()).unwrap();
        assert!(window.refresh(&other_target, other.to_string()).is_err());
    }

    #[test]
    fn ink_identity_includes_chapter_directory_or_archive() {
        let target = |selection: serde_json::Value| {
            serde_json::from_value::<Target>(json!({
                "repo":{"backendId":"A"}, "mode":"ink",
                "book":{"key":"test","shared":{"id":"work"},"inkTarget":selection}
            }))
            .unwrap()
        };
        let first = target(json!({"directory":"书/01"}));
        assert!(first == target(json!({"directory":"书/01"})));
        assert!(first != target(json!({"directory":"书/02"})));
        assert!(first != target(json!({"archive":"书/01"})));
        assert!(target(json!({"archive":"书/01.cbz"})) != target(json!({"archive":"书/02.cbz"})));
    }

    #[test]
    fn stopping_and_rejoining_then_deleting_invalidates_only_that_repository() {
        async_runtime::block_on(async {
            let temp = tempfile::tempdir().unwrap();
            let state = temp.path().join("device");
            let root = temp.path().canonicalize().unwrap().join("work");
            fs::create_dir(&root).unwrap();
            fs::write(root.join("keep.txt"), "keep").unwrap();
            let device = Receiver::open_device(&state).unwrap();
            let folder = FolderReplica::open(&device, &root).unwrap();
            folder.initialize_files().unwrap();
            let pairing = folder.create_repository().await.unwrap();
            let id = Receiver::repository_id(&pairing).unwrap();
            folder.rebuild_storage(StorageKind::Blocks).unwrap();
            let desktop = Desktop {
                settings_path: state.join("desktop.json"),
                preferences: Default::default(),
                listener: Default::default(),
                repositories: Default::default(),
                folder_changes: Default::default(),
                startup: tokio::sync::watch::channel(Some(Vec::new())).0,
            };
            desktop
                .register_folder(id.clone(), folder, pairing.clone())
                .await
                .unwrap();
            desktop
                .save(|prefs| {
                    set(&mut prefs.plugins, LIBRARY, None, true);
                    set(&mut prefs.plugins, INK, None, true);
                })
                .unwrap();
            let windows = ReaderContexts::default();
            let old = context(&id, "ink");
            let old_session = old.session.clone();
            let live = || {
                context(&id, "ink")
                    .target
                    .check_live(&desktop.preferences.lock().unwrap())
            };
            assert!(live().is_ok());
            {
                let mut map = windows.0.lock().unwrap();
                map.insert("A-ink".into(), old);
                map.insert("A-book".into(), context(&id, "book"));
                map.insert("B".into(), context("B", "ink"));
            }
            let remove = |directory| {
                crate::remove_local(&desktop, id.clone(), false, directory, |removed| {
                    windows.remove_repo(removed);
                })
            };
            assert!(remove(Some(temp.path().to_owned())).await.is_err());
            assert_eq!(windows.0.lock().unwrap().len(), 3);
            remove(None).await.unwrap();
            assert!(live().is_err());
            assert_eq!(windows.0.lock().unwrap().len(), 1);
            assert!(windows.0.lock().unwrap().contains_key("B"));

            let folder = FolderReplica::open(&device, &root).unwrap();
            desktop
                .register_folder(id.clone(), folder, pairing)
                .await
                .unwrap();
            assert!(live().is_ok());
            let fresh = context(&id, "ink");
            assert!(
                windows
                    .0
                    .lock()
                    .unwrap()
                    .insert("A-ink".into(), fresh)
                    .is_none()
            );
            windows.remove_session("A-ink", &old_session);
            assert!(windows.0.lock().unwrap().contains_key("A-ink"));
            remove(Some(root.clone())).await.unwrap();
            assert!(live().is_err());
            assert_eq!(windows.0.lock().unwrap().len(), 1);
            assert!(windows.0.lock().unwrap().contains_key("B"));
            assert_eq!(fs::read(root.join("keep.txt")).unwrap(), b"keep");
        });
    }

    #[test]
    fn book_and_ink_are_distinct_and_only_access_their_repo() {
        let book = context("A", "book");
        let mut ink = context("A", "ink");
        assert!(book.target == context("A", "book").target);
        assert!(book.target != ink.target);
        assert!(book.target != context("B", "book").target);
        let args = json!({"id":"A","plugin":INK,"path":"test/a.jpg"});
        for command in ["preview_file", "card_thumbnail"] {
            for entry in [&book, &ink] {
                assert!(entry.permits(command, &args));
                assert!(!entry.permits(command, &json!({"id":"B"})));
                assert!(!entry.permits("plugin_manager", &args));
            }
        }
        assert!(book.permits("reading_page", &args));
        for command in ["reader_plugin", "plugin_open"] {
            assert!(!book.permits(command, &args));
            assert!(ink.permits(command, &args));
        }
        assert!(!ink.permits("plugin_open", &json!({"id":"A","plugin":"other"})));
        assert!(!ink.permits("preview_file", &json!({"id":"A","path":"test/other.jpg"})));
        ink.tokens.insert("mine".into());
        for command in ["plugin_read", "plugin_close"] {
            assert!(ink.permits(command, &json!({"token":"mine"})));
            assert!(!ink.permits(command, &json!({"token":"other"})));
        }
    }

    #[test]
    fn revoke_uses_effective_scope_and_never_revives_old_windows() {
        let mut registry = Registry::default();
        set(&mut registry, LIBRARY, None, true);
        set(&mut registry, INK, None, true);
        set(&mut registry, LIBRARY, Some("B"), true);
        let windows = ReaderContexts::default();
        for (label, repo, mode) in [
            ("A-book", "A", "book"),
            ("A-ink", "A", "ink"),
            ("B-ink", "B", "ink"),
        ] {
            windows
                .0
                .lock()
                .unwrap()
                .insert(label.into(), context(repo, mode));
        }
        assert!(windows.revoke(&registry).is_empty());
        set(&mut registry, INK, Some("A"), false);
        assert_eq!(windows.revoke(&registry), ["A-ink"]);
        set(&mut registry, INK, Some("A"), true);
        assert_eq!(windows.0.lock().unwrap().len(), 2);
        set(&mut registry, LIBRARY, None, false);
        assert_eq!(windows.revoke(&registry), ["A-book"]);
        set(&mut registry, LIBRARY, Some("B"), false);
        assert_eq!(windows.revoke(&registry), ["B-ink"]);
        assert!(windows.0.lock().unwrap().is_empty());
    }

    #[test]
    fn revoking_library_closes_only_its_grants() {
        let open = || {
            plugin_io::open(
                INK.into(),
                "A".into(),
                Access::Comic,
                "book.cbz".into(),
                fs::File::open(concat!(
                    env!("CARGO_MANIFEST_DIR"),
                    "/../tests/fixtures/sdk3/book.cbz"
                ))
                .unwrap(),
            )
            .unwrap()
            .token
        };
        let page = || plugin_io::ReadRequest::Page {
            index: 0,
            thumbnail: false,
        };
        let standalone = open();
        let replaced = open();
        let mut previous = context("A", "ink");
        previous.tokens.insert(replaced.clone());
        let target: Target = serde_json::from_str(&previous.data).unwrap();
        let mut changed: serde_json::Value = serde_json::from_str(&previous.data).unwrap();
        changed["book"]["pages"][0]["file"]["contentHash"] = json!("new");
        assert!(
            !previous
                .refresh(&target, previous.data.to_string())
                .unwrap()
        );
        assert!(plugin_io::read(&replaced, page()).is_ok());
        assert!(previous.refresh(&target, changed.to_string()).unwrap());
        assert!(plugin_io::read(&replaced, page()).is_err());
        let reader = open();
        let mut ink = context("A", "ink");
        ink.tokens.insert(reader.clone());
        let windows = ReaderContexts::default();
        windows.0.lock().unwrap().insert("A-ink".into(), ink);
        let mut registry = Registry::default();
        set(&mut registry, INK, None, true);
        set(&mut registry, LIBRARY, None, true);
        assert!(windows.revoke(&registry).is_empty());
        assert!(plugin_io::read(&reader, page()).is_ok());
        set(&mut registry, LIBRARY, None, false);
        assert_eq!(windows.revoke(&registry), ["A-ink"]);
        assert!(plugin_io::read(&reader, page()).is_err());
        assert!(plugin_io::read(&standalone, page()).is_ok());
        plugin_io::close(&standalone);
    }
}
