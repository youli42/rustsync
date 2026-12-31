//! Reader webviews use a separate, read-only command table. The main window
//! (including standalone Ink) keeps the regular file and plugin commands.
use super::*;
use rustsync::plugins::Registry;
use std::collections::{HashMap, HashSet};
use tauri::{
    WebviewWindow,
    ipc::{Invoke, InvokeBody},
};
use tokio::sync::Notify;

const INK: &str = "example.ink-reader";

#[derive(Default)]
pub(crate) struct ReaderContexts {
    sessions: Mutex<HashMap<String, ReaderContext>>,
    opening: tokio::sync::Mutex<()>,
}

struct ReaderContext {
    target: Target,
    data: Arc<String>,
    files: HashMap<String, String>,
    session: Arc<()>,
    closing: Option<Arc<Notify>>,
    tokens: HashSet<String>,
}

enum CloseAction {
    Allow,
    Pending,
    Flush(Arc<Notify>),
}

impl Drop for ReaderContext {
    fn drop(&mut self) {
        self.close_grants();
    }
}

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
        if !prefs.repositories.contains_key(&self.repo.id)
            || prefs.removals.contains_key(&self.repo.id)
        {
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
    fn refresh(&mut self, mut next: Self) -> Result<bool, String> {
        if !self.target.same_work(&next.target) {
            return Err("阅读窗口与作品不匹配".into());
        }
        if self.data == next.data {
            return Ok(false);
        }
        next.session = self.session.clone();
        *self = next;
        Ok(true)
    }

    fn parse(data: String) -> Result<Self, String> {
        let value: serde_json::Value = serde_json::from_str(&data).map_err(message)?;
        let target = Target::deserialize(&value).map_err(message)?;
        let files = context_files(&value["book"], &target)?;
        Ok(Self {
            target,
            data: Arc::new(data),
            files,
            session: Arc::new(()),
            closing: None,
            tokens: Default::default(),
        })
    }

    fn verify(&self, folder: &FolderReplica) -> Result<(), String> {
        folder
            .verify_indexed_files(
                self.files
                    .iter()
                    .map(|(path, hash)| (path.as_str(), hash.as_str())),
            )
            .map_err(|_| "作品已变化或不可用，请刷新媒体库并重新打开".to_owned())
    }

    fn permits(&self, command: &str, args: &serde_json::Value) -> bool {
        if command == "reader_close_ready" {
            return self.closing.is_some();
        }
        if self.closing.is_some() && command != "reader_verify" {
            return false;
        }
        let same_repo = args["id"].as_str() == Some(&self.target.repo.id);
        let revision = args["path"].as_str().and_then(|path| self.files.get(path));
        let in_context = revision.is_some();
        let ink = self.target.mode == Mode::Ink;
        match command {
            "reader_context" => true,
            "reader_plugin" => ink,
            "reading_page" => !ink && same_repo && in_context,
            "reader_verify" => {
                same_repo && revision.is_some_and(|hash| args["expected"].as_str() == Some(hash))
            }
            "preview_file" | "card_thumbnail" => same_repo && in_context,
            "plugin_open" => {
                ink && same_repo
                    && in_context
                    && args["plugin"] == INK
                    && matches!(&self.target.book.ink_target, Some(InkTarget::Archive(path)) if args["path"].as_str() == Some(path))
            }
            "plugin_read" | "plugin_close" => {
                ink && args["token"]
                    .as_str()
                    .is_some_and(|t| self.tokens.contains(t))
            }
            _ => false,
        }
    }
}

fn context_files(
    book: &serde_json::Value,
    target: &Target,
) -> Result<HashMap<String, String>, String> {
    let invalid = "阅读文件与所选作品不匹配";
    let path = book["path"].as_str().ok_or(invalid)?;
    let root = book["root"].as_str().ok_or(invalid)?;
    let kind = book["kind"].as_str().ok_or(invalid)?;
    let key: (String, String) =
        serde_json::from_str(target.book.key.as_deref().ok_or(invalid)?).map_err(|_| invalid)?;
    if key.0 != kind
        || key.1 != path
        || !matches!(kind, "图片" | "漫画" | "小说")
        || (kind == "小说" && target.mode == Mode::Ink)
    {
        return Err(invalid.into());
    }
    fn parent(p: &str) -> &str {
        p.rsplit_once('/').map_or("", |(dir, _)| dir)
    }
    let inside = |p: &str| {
        root.is_empty()
            || p.strip_prefix(root)
                .is_some_and(|rest| rest.starts_with('/'))
    };
    let pages = book["pages"]
        .as_array()
        .filter(|p| !p.is_empty())
        .ok_or(invalid)?;
    let mut files = HashMap::new();
    let mut add = |file: &serde_json::Value, art: bool, archive: bool| -> Result<(), String> {
        let name = file["path"].as_str().ok_or(invalid)?;
        let hash = file["contentHash"]
            .as_str()
            .filter(|s| !s.is_empty())
            .ok_or(invalid)?;
        let ext = name.rsplit_once('.').ok_or(invalid)?.1.to_ascii_lowercase();
        let image = matches!(
            ext.as_str(),
            "jpg" | "jpeg" | "png" | "webp" | "gif" | "bmp" | "avif" | "ico"
        );
        let allowed = if art {
            kind == "小说" && image && inside(name)
        } else {
            let belongs = if name == path {
                pages.len() == 1 && root == parent(path)
            } else {
                // Only comics group images from chapter subdirectories.
                let dir = parent(name);
                root == path
                    && (dir == root || (kind == "漫画" && !root.is_empty() && parent(dir) == root))
            };
            let format = match &target.book.ink_target {
                Some(InkTarget::Directory(dir)) => !archive && image && parent(name) == dir,
                Some(InkTarget::Archive(selected)) => {
                    archive
                        && kind == "漫画"
                        && name == path
                        && selected == name
                        && matches!(ext.as_str(), "cbz" | "cbr" | "zip" | "rar")
                }
                None if kind == "小说" => !archive && matches!(ext.as_str(), "txt" | "md"),
                None => !archive && image,
            };
            belongs && format
        };
        if !allowed
            || files
                .insert(name.to_owned(), hash.to_owned())
                .is_some_and(|old| old != hash)
        {
            return Err(invalid.into());
        }
        Ok(())
    };
    for page in pages {
        add(
            &page["file"],
            false,
            page["archive"].as_bool().unwrap_or(false),
        )?;
        if let Some(arts) = page["arts"].as_array() {
            for art in arts {
                add(art, true, false)?;
            }
        }
    }
    Ok(files)
}

impl ReaderContexts {
    // A logical work can be reopened before the previous native window has
    // finished closing. Never reassign its IPC identity to the new session.
    fn active_label(&self, target: &Target) -> Result<Option<String>, String> {
        Ok(self
            .sessions
            .lock()
            .map_err(message)?
            .iter()
            .find(|(_, context)| context.closing.is_none() && context.target.same_work(target))
            .map(|(label, _)| label.clone()))
    }

    fn fresh_label(logical: &str) -> String {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(1);
        format!("{logical}-{}", NEXT.fetch_add(1, Ordering::Relaxed))
    }

    fn request_close(&self, label: &str) -> CloseAction {
        let mut map = self.sessions.lock().unwrap();
        let Some(entry) = map.get_mut(label) else {
            return CloseAction::Allow;
        };
        if entry.target.mode == Mode::Ink {
            // Ink has no pending scroll position.
            map.remove(label);
            return CloseAction::Allow;
        }
        if entry.closing.is_some() {
            return CloseAction::Pending;
        }
        let ready = Arc::new(Notify::new());
        entry.closing = Some(ready.clone());
        CloseAction::Flush(ready)
    }

    fn remove_session(&self, label: &str, session: &Arc<()>) {
        if let Ok(mut map) = self.sessions.lock()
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
        self.sessions.lock().unwrap().retain(|label, context| {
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
    let map = contexts.sessions.lock().map_err(message)?;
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
        reader_close_ready,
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
fn reader_close_ready(window: WebviewWindow, contexts: State<ReaderContexts>) {
    if let Some(ready) = contexts
        .sessions
        .lock()
        .unwrap()
        .get(window.label())
        .and_then(|entry| entry.closing.as_ref())
    {
        ready.notify_one();
    }
}

#[tauri::command]
fn reader_context(
    window: WebviewWindow,
    contexts: State<ReaderContexts>,
) -> Result<String, String> {
    let map = contexts.sessions.lock().map_err(message)?;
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
    window: WebviewWindow,
    contexts: State<'_, ReaderContexts>,
    desktop: State<'_, Desktop>,
    id: String,
    path: String,
    expected: String,
) -> Result<(), String> {
    let document = contexts
        .sessions
        .lock()
        .map_err(message)?
        .get(window.label())
        .ok_or("阅读数据不可用")?
        .data
        .clone();
    let repo = desktop.repository(&id).await?;
    async_runtime::spawn_blocking(move || {
        repo.folder
            .verify_indexed_files([(path.as_str(), expected.as_str())])
            .map_err(|_| "作品已变化或不可用，请刷新媒体库并重新打开".to_owned())
    })
    .await
    .map_err(message)??;
    let sessions = contexts.sessions.lock().map_err(message)?;
    let current = sessions
        .get(window.label())
        .filter(|entry| Arc::ptr_eq(&document, &entry.data))
        .ok_or("阅读窗口已关闭或更新")?;
    current
        .target
        .check_live(&*desktop.preferences.lock().map_err(message)?)
}

#[tauri::command]
fn reader_plugin(
    window: WebviewWindow,
    contexts: State<ReaderContexts>,
    desktop: State<Desktop>,
) -> Result<serde_json::Value, String> {
    let map = contexts.sessions.lock().map_err(message)?;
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
        .sessions
        .lock()
        .map_err(message)?
        .get(window.label())
        .ok_or("阅读数据不可用")?
        .data
        .clone();
    let grant = crate::plugin_open(desktop, plugin, id, path).await?;
    let mut map = contexts.sessions.lock().map_err(message)?;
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
    if let Some(context) = contexts.sessions.lock().unwrap().get_mut(window.label())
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
) -> Result<bool, String> {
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
    let next = ReaderContext::parse(context)?;
    let desktop = app.state::<Desktop>();
    next.target
        .check_live(&*desktop.preferences.lock().map_err(message)?)?;
    let repository = desktop.repository(&next.target.repo.id).await?;
    let contexts = app.state::<ReaderContexts>();
    // Serialize opens through native creation, without blocking revocation.
    let _opening = contexts.opening.lock().await;
    let source = repository.clone();
    let next = async_runtime::spawn_blocking(move || {
        next.verify(&source.folder)?;
        Ok::<_, String>(next)
    })
    .await
    .map_err(message)??;

    let (label, session, existing, refresh) = {
        let _guard = desktop.folder_changes.lock().await;
        if !Arc::ptr_eq(
            &repository,
            &desktop.repository(&next.target.repo.id).await?,
        ) {
            return Err("仓库已重新加入，请刷新".into());
        }
        next.target
            .check_live(&*desktop.preferences.lock().map_err(message)?)?;
        let active = contexts.active_label(&next.target)?;
        let window = active.as_deref().and_then(|id| app.get_webview_window(id));
        let mut map = contexts.sessions.lock().map_err(message)?;
        if let Some(window) = window
            && let Some(entry) = map.get_mut(window.label())
            && entry.closing.is_none()
        {
            (
                window.label().to_owned(),
                entry.session.clone(),
                Some(window),
                entry.refresh(next)?,
            )
        } else {
            if let Some(id) = active
                && map.get(&id).is_some_and(|entry| entry.closing.is_none())
            {
                map.remove(&id);
            }
            let label = ReaderContexts::fresh_label(&label);
            let session = next.session.clone();
            map.insert(label.clone(), next);
            (label, session, None, false)
        }
    };
    if let Some(window) = existing {
        if refresh {
            // Retire the old document before pagehide. No context data is
            // interpolated into JavaScript; the new page calls reader_context.
            if let Err(error) = window.eval(
                "window.dispatchEvent(new Event('rustsync-reader-retire')); location.reload();",
            ) {
                contexts.remove_session(&label, &session);
                let _ = window.destroy();
                return Err(message(error));
            }
        }
        window.unminimize().map_err(message)?;
        window.set_title(&title).map_err(message)?;
        window.show().map_err(message)?;
        window.set_focus().map_err(message)?;
        return Ok(true);
    }
    let window = tauri::WebviewWindowBuilder::new(
        &app,
        &label,
        tauri::WebviewUrl::App("builtins/library/reading.html".into()),
    )
    .title(title)
    .inner_size(1040.0, 760.0)
    .min_inner_size(640.0, 480.0)
    .build();
    let window = match window {
        Ok(window) => window,
        Err(error) => {
            contexts.remove_session(&label, &session);
            eprintln!("无法创建阅读窗口: {error}");
            // Only native creation failures allow embedded fallback.
            return Ok(false);
        }
    };
    let handle = app.clone();
    let window_label = label.clone();
    let window_session = session.clone();
    window.on_window_event(move |event| match event {
        tauri::WindowEvent::CloseRequested { api, .. } => {
            let action = handle
                .state::<ReaderContexts>()
                .request_close(&window_label);
            if matches!(action, CloseAction::Allow) {
                return;
            }
            api.prevent_close();
            let CloseAction::Flush(ready) = action else {
                return;
            };
            let app = handle.clone();
            let label = window_label.clone();
            let session = window_session.clone();
            async_runtime::spawn(async move {
                // pagehide is too late for async IPC. Only a normal close waits.
                // A crashed or still-loading webview must not trap the window.
                if let Some(window) = app.get_webview_window(&label) {
                    if window
                        .eval("window.dispatchEvent(new Event('rustsync-reader-close'));")
                        .is_ok()
                    {
                        let _ = tokio::time::timeout(
                            std::time::Duration::from_secs(2),
                            ready.notified(),
                        )
                        .await;
                    }
                    app.state::<ReaderContexts>()
                        .remove_session(&label, &session);
                    let _ = window.destroy();
                }
            });
        }
        tauri::WindowEvent::Destroyed => handle
            .state::<ReaderContexts>()
            .remove_session(&window_label, &window_session),
        _ => {}
    });
    // Settings may have changed while the native window was being built.
    if !contexts
        .sessions
        .lock()
        .map_err(message)?
        .get(&label)
        .is_some_and(|entry| Arc::ptr_eq(&entry.session, &session))
    {
        let _ = window.destroy();
        return Err("阅读权限已失效".into());
    }
    window.set_focus().map_err(message)?;
    Ok(true)
}

#[cfg(all(test, windows))]
mod webview;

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
        let mut data = json!({"repo":{"backendId":repo},"book":{"key":"[\"图片\",\"test\"]","kind":"图片","root":"test","path":"test","pages":[{"file":{"path":"test/a.jpg","contentHash":"initial"}}]},"mode":mode});
        if mode == "ink" {
            data["book"]["inkTarget"] = json!({"directory":"test"});
        }
        ReaderContext::parse(data.to_string()).unwrap()
    }

    #[test]
    fn closing_allows_one_final_verification_but_no_reuse_or_new_reads() {
        let windows = ReaderContexts::default();
        let book = context("A", "book");
        let args = json!({"id":"A","path":"test/a.jpg","expected":"initial"});
        assert!(!book.permits("reader_close_ready", &args));
        windows.sessions.lock().unwrap().insert("book".into(), book);
        assert!(matches!(
            windows.request_close("book"),
            CloseAction::Flush(_)
        ));
        assert!(matches!(
            windows.request_close("book"),
            CloseAction::Pending
        ));
        assert!(
            windows
                .active_label(&context("A", "book").target)
                .unwrap()
                .is_none()
        );
        {
            let sessions = windows.sessions.lock().unwrap();
            let closing = &sessions["book"];
            assert!(closing.permits("reader_close_ready", &args));
            assert!(closing.permits("reader_verify", &args));
            assert!(!closing.permits("preview_file", &args));
            assert!(!closing.permits(
                "reader_verify",
                &json!({"id":"A","path":"test/a.jpg","expected":"changed"})
            ));
        }
        assert_eq!(windows.revoke(&Registry::default()), ["book"]);
        assert!(matches!(windows.request_close("book"), CloseAction::Allow));
        windows
            .sessions
            .lock()
            .unwrap()
            .insert("ink".into(), context("A", "ink"));
        assert!(matches!(windows.request_close("ink"), CloseAction::Allow));
        assert!(windows.sessions.lock().unwrap().is_empty());
    }

    #[test]
    fn rapid_reopen_ignores_a_revoked_window_awaiting_native_destruction() {
        let windows = ReaderContexts::default();
        let old = context("A", "book");
        let session = old.session.clone();
        let logical = "reader-book-one";
        let first = ReaderContexts::fresh_label(logical);
        windows.sessions.lock().unwrap().insert(first.clone(), old);
        let fresh = context("A", "book");
        let lookup = |target: &Target| windows.active_label(target).unwrap();
        assert_eq!(lookup(&fresh.target), Some(first.clone()));
        assert_eq!(
            windows.revoke(&Registry::default()),
            std::slice::from_ref(&first)
        );
        assert_eq!(lookup(&fresh.target), None);
        let second = ReaderContexts::fresh_label(logical);
        assert_ne!(first, second);
        windows
            .sessions
            .lock()
            .unwrap()
            .insert(second.clone(), fresh);
        windows.remove_session(&first, &session);
        assert!(!windows.sessions.lock().unwrap().contains_key(&first));
        assert_eq!(lookup(&context("A", "book").target), Some(second));
    }

    #[test]
    fn selection_rejects_sibling_work_wrong_ink_chapter_and_unrelated_art() {
        let mut ink: serde_json::Value = serde_json::from_str(&context("A", "ink").data).unwrap();
        for path in ["test2/a.jpg", "test/other/a.jpg", "test/a.txt"] {
            ink["book"]["pages"][0]["file"]["path"] = json!(path);
            assert!(ReaderContext::parse(ink.to_string()).is_err());
        }
        ink["book"]["pages"][0]["file"]["path"] = json!("test/a.jpg");
        ink["book"]["pages"][0]["arts"] = json!([{"path":"test/a.txt","contentHash":"h"}]);
        assert!(ReaderContext::parse(ink.to_string()).is_err());
        let mut comic = json!({"repo":{"backendId":"A"},"mode":"ink","book":{
            "key":"[\"漫画\",\"test\"]","path":"test","kind":"漫画","root":"test","inkTarget":{"directory":"test/01"},
            "pages":[{"file":{"path":"test/01/a.jpg","contentHash":"h"}}]}});
        assert!(ReaderContext::parse(comic.to_string()).is_ok());
        comic["book"]["inkTarget"]["directory"] = json!("test/02");
        assert!(ReaderContext::parse(comic.to_string()).is_err());
        let mut single = json!({"repo":{"backendId":"A"},"mode":"book","book":{
            "key":"[\"小说\",\"test/a.txt\"]","path":"test/a.txt","kind":"小说","root":"test",
            "pages":[{"file":{"path":"test/a.txt","contentHash":"h"},"arts":[{"path":"test/art/a.jpg","contentHash":"a"}]}]}});
        assert!(ReaderContext::parse(single.to_string()).is_ok());
        single["book"]["pages"][0]["arts"][0]["path"] = json!("test2/a.jpg");
        assert!(ReaderContext::parse(single.to_string()).is_err());
    }

    #[test]
    fn refresh_replaces_changed_documents_but_keeps_the_window_session() {
        let mut window = context("A", "book");
        let session = window.session.clone();
        let mut data: serde_json::Value = serde_json::from_str(&window.data).unwrap();
        let mut refresh = |value: &serde_json::Value| {
            let previous = window.data.clone();
            let json = value.to_string();
            assert!(
                window
                    .refresh(ReaderContext::parse(json.clone()).unwrap())
                    .unwrap()
            );
            assert!(!Arc::ptr_eq(&window.data, &previous));
            assert_eq!(*window.data, json);
            assert!(Arc::ptr_eq(&window.session, &session));
            let current = window.data.clone();
            assert!(!window.refresh(ReaderContext::parse(json).unwrap()).unwrap());
            assert!(Arc::ptr_eq(&window.data, &current));
        };
        data["book"]["pages"][0]["file"]["contentHash"] = json!("old");
        refresh(&data);
        data["book"]["pages"][0]["file"]["contentHash"] = json!("new");
        refresh(&data);
        data["book"]["pages"]
            .as_array_mut()
            .unwrap()
            .push(json!({"file":{"path":"test/b.jpg","contentHash":"h"}}));
        refresh(&data);
        data["start"] = json!({"index":1,"page":0});
        refresh(&data);
        data["book"]["pages"].as_array_mut().unwrap().remove(0);
        data["start"]["index"] = json!(0);
        refresh(&data);
        let other = context("B", "book");
        assert!(window.refresh(other).is_err());
        assert_eq!(*window.data, data.to_string());
    }

    #[test]
    fn shared_work_allows_path_refresh_but_rejects_another_work() {
        let data = json!({
            "repo": {"backendId": "A"},
            "book": {"key": "[\"小说\",\"old\"]", "shared": {"id": "work"}, "path":"old","root":"old","kind":"小说",
                "pages": [{"file": {"path": "old/a.txt","contentHash":"h"}}]},
            "mode": "book"
        });
        let mut window = ReaderContext::parse(data.to_string()).unwrap();
        let mut moved = data.clone();
        moved["book"]["key"] = json!("[\"小说\",\"new\"]");
        moved["book"]["pages"][0]["file"]["path"] = json!("new/a.txt");
        moved["book"]["root"] = json!("new");
        moved["book"]["path"] = json!("new");
        assert!(
            window
                .refresh(ReaderContext::parse(moved.to_string()).unwrap())
                .is_ok()
        );
        moved["book"]["shared"]["id"] = json!("other-work");
        assert!(
            window
                .refresh(ReaderContext::parse(moved.to_string()).unwrap())
                .is_err()
        );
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
    fn opening_and_sending_require_the_current_indexed_revision() {
        async_runtime::block_on(async {
            let temp = tempfile::tempdir().unwrap();
            let root = temp.path().canonicalize().unwrap().join("work");
            fs::create_dir(&root).unwrap();
            fs::write(root.join("book.txt"), "old").unwrap();
            let device = Receiver::open_device(&temp.path().join("device")).unwrap();
            let folder = FolderReplica::open(&device, &root).unwrap();
            folder.initialize_files().unwrap();
            let pairing = folder.create_repository().await.unwrap();
            let hash = folder.indexed_hash("book.txt").unwrap();
            let book = ReaderContext::parse(
                json!({"repo":{"backendId":"A"},"mode":"book","book":{
                "key":"[\"小说\",\"book.txt\"]","path":"book.txt","kind":"小说","root":"",
                "pages":[{"file":{"path":"book.txt","contentHash":hash}}]}})
                .to_string(),
            )
            .unwrap();
            let mut position: rustsync::ReadingPosition = serde_json::from_value(json!({
                "chapter":"book.txt","hash":hash,"page":0,"scroll":0,"work":"work","device":"device","time":1
            })).unwrap();
            assert!(book.verify(&folder).is_ok());
            let check = |path: Option<&str>, position: &rustsync::ReadingPosition| {
                check_source(&folder, path, position)
            };
            assert!(check(Some("book.txt"), &position).is_ok());
            assert!(check(None, &position).is_err());
            assert!(check(Some("../book.txt"), &position).is_err());
            position.chapter = "ook.txt".into();
            assert!(check(Some("book.txt"), &position).is_err());
            position.chapter = "book.txt".into();
            fs::write(root.join("book.txt"), "new content").unwrap();
            folder.sync(&pairing, false, false).await.unwrap();
            assert!(book.verify(&folder).is_err());
            assert!(check(Some("book.txt"), &position).is_err());
            position.hash = folder.indexed_hash("book.txt").unwrap();
            assert!(check(Some("book.txt"), &position).is_ok());
        });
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
                let mut map = windows.sessions.lock().unwrap();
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
            assert_eq!(windows.sessions.lock().unwrap().len(), 3);
            remove(None).await.unwrap();
            assert!(live().is_err());
            assert_eq!(windows.sessions.lock().unwrap().len(), 1);
            assert!(windows.sessions.lock().unwrap().contains_key("B"));

            let folder = FolderReplica::open(&device, &root).unwrap();
            desktop
                .register_folder(id.clone(), folder, pairing)
                .await
                .unwrap();
            assert!(live().is_ok());
            let fresh = context(&id, "ink");
            assert!(
                windows
                    .sessions
                    .lock()
                    .unwrap()
                    .insert("A-ink".into(), fresh)
                    .is_none()
            );
            windows.remove_session("A-ink", &old_session);
            assert!(windows.sessions.lock().unwrap().contains_key("A-ink"));
            remove(Some(root.clone())).await.unwrap();
            assert!(live().is_err());
            assert_eq!(windows.sessions.lock().unwrap().len(), 1);
            assert!(windows.sessions.lock().unwrap().contains_key("B"));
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
        assert!(!book.permits("reader_plugin", &args));
        assert!(ink.permits("reader_plugin", &args));
        assert!(!ink.permits("plugin_open", &args));
        let archive = ReaderContext::parse(json!({"repo":{"backendId":"A"},"mode":"ink","book":{
            "key":"[\"漫画\",\"test.cbz\"]","path":"test.cbz","kind":"漫画","root":"","inkTarget":{"archive":"test.cbz"},
            "pages":[{"archive":true,"file":{"path":"test.cbz","contentHash":"h"}}]}}).to_string()).unwrap();
        assert!(archive.permits(
            "plugin_open",
            &json!({"id":"A","plugin":INK,"path":"test.cbz"})
        ));
        assert!(ink.permits(
            "reader_verify",
            &json!({"id":"A","path":"test/a.jpg","expected":"initial"})
        ));
        assert!(!ink.permits(
            "reader_verify",
            &json!({"id":"A","path":"test/a.jpg","expected":"wrong"})
        ));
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
                .sessions
                .lock()
                .unwrap()
                .insert(label.into(), context(repo, mode));
        }
        assert!(windows.revoke(&registry).is_empty());
        set(&mut registry, INK, Some("A"), false);
        assert_eq!(windows.revoke(&registry), ["A-ink"]);
        set(&mut registry, INK, Some("A"), true);
        assert_eq!(windows.sessions.lock().unwrap().len(), 2);
        set(&mut registry, LIBRARY, None, false);
        assert_eq!(windows.revoke(&registry), ["A-book"]);
        set(&mut registry, LIBRARY, Some("B"), false);
        assert_eq!(windows.revoke(&registry), ["B-ink"]);
        assert!(windows.sessions.lock().unwrap().is_empty());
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
        let mut changed: serde_json::Value = serde_json::from_str(&previous.data).unwrap();
        changed["book"]["pages"][0]["file"]["contentHash"] = json!("new");
        assert!(
            !previous
                .refresh(ReaderContext::parse(previous.data.to_string()).unwrap())
                .unwrap()
        );
        assert!(plugin_io::read(&replaced, page()).is_ok());
        assert!(
            previous
                .refresh(ReaderContext::parse(changed.to_string()).unwrap())
                .unwrap()
        );
        assert!(plugin_io::read(&replaced, page()).is_err());
        let reader = open();
        let mut ink = context("A", "ink");
        ink.tokens.insert(reader.clone());
        let windows = ReaderContexts::default();
        windows.sessions.lock().unwrap().insert("A-ink".into(), ink);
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
