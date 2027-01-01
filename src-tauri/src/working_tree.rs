//! Local discovery for desktop, Android and the Linux service. Explorer
//! projection has a separate watcher and never consumes replica events.
use notify::{Event, RecommendedWatcher, RecursiveMode, Watcher};
use std::{
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::sync::Notify;

// The app has one sync scheduler. A permit wakes it without queueing one job
// per write. Each repository retains its own dirty bit while busy or paused.
static WAKE: Notify = Notify::const_new();

pub(super) async fn changed() {
    WAKE.notified().await;
    tokio::time::sleep(Duration::from_millis(400)).await;
}

// Reattach and reconcile even if a mount silently dropped notifications.
// When registration fails, every scheduled exchange includes a local scan.
const RECHECK: Duration = Duration::from_secs(300);
const RETRY: Duration = Duration::from_secs(30);

#[derive(Default)]
struct Signal {
    dirty: AtomicBool,
    failed: AtomicBool,
}

#[derive(Default)]
pub(super) struct Changes {
    watcher: Option<RecommendedWatcher>,
    signal: Arc<Signal>,
    renew: Option<Instant>,
    retry_scan: bool,
    idle: Idle,
}

#[derive(Default)]
struct Idle {
    last_files: Option<usize>,
    rounds: u32,
    next: Option<Instant>,
}

impl Idle {
    fn record(&mut self, files: usize, bytes: u64, now: Instant) {
        if self.last_files.replace(files) == Some(files) && bytes == 0 {
            self.rounds = (self.rounds + 1).min(3);
        } else {
            self.rounds = 0;
        }
        self.next = Some(now + Duration::from_secs(3 << self.rounds));
    }
    fn due(&self, now: Instant) -> bool {
        self.next.is_none_or(|at| now >= at)
    }
}

fn relevant(root: &Path, event: &Event) -> bool {
    use notify::{
        EventKind,
        event::{AccessKind, AccessMode},
    };
    if event.need_rescan() {
        return true;
    }
    // inotify also reports our own scans and file previews.
    if matches!(event.kind,EventKind::Access(kind) if !matches!(kind,AccessKind::Close(AccessMode::Write)))
    {
        return false;
    }
    event.paths.is_empty()
        || event.paths.iter().any(|path| {
            let Ok(relative) = path.strip_prefix(root) else {
                return true;
            };
            !relative
                .iter()
                .any(|part| part.eq_ignore_ascii_case(".RustSync"))
        })
}

impl Changes {
    fn attach(&mut self, root: &Path) -> notify::Result<()> {
        let signal = self.signal.clone();
        let directory = root.to_owned();
        let mut watcher = RecommendedWatcher::new(
            move |event: notify::Result<Event>| {
                match event {
                    Ok(event) if !relevant(&directory, &event) => return,
                    Ok(event) if event.need_rescan() => {
                        signal.failed.store(true, Ordering::Release)
                    }
                    Err(_) => signal.failed.store(true, Ordering::Release),
                    _ => {}
                }
                if !signal.dirty.swap(true, Ordering::AcqRel) {
                    WAKE.notify_one();
                }
            },
            notify::Config::default().with_follow_symlinks(false),
        )?;
        watcher.watch(root, RecursiveMode::Recursive)?;
        self.watcher = Some(watcher);
        Ok(())
    }

    pub fn notified(&self) -> bool {
        self.signal.dirty.load(Ordering::Acquire)
    }

    pub fn due(&self, periodic: bool, peer_due: bool, now: Instant) -> bool {
        self.notified()
            || (periodic
                && (self.renew.is_some_and(|at| now >= at) || (peer_due && self.idle.due(now))))
    }

    pub fn completed(&mut self, files: usize, bytes: u64, now: Instant) {
        if !cfg!(windows) {
            self.idle.record(files, bytes, now);
        }
    }

    // Consume events before scanning, never after: edits during a scan must
    // survive until the next sync. One bit coalesces all events in a tick.
    pub fn begin(&mut self, root: &Path, force: bool) -> bool {
        let now = Instant::now();
        let renew = self.renew.is_none_or(|deadline| now >= deadline)
            || self.signal.failed.swap(false, Ordering::AcqRel);
        if renew {
            self.watcher = None;
            self.signal = Arc::default();
            self.renew = Some(
                now + match self.attach(root) {
                    Ok(()) => RECHECK,
                    Err(error) => {
                        eprintln!("Watch {}: {error}; falling back to scans", root.display());
                        RETRY
                    }
                },
            );
        }
        let dirty = self.signal.dirty.swap(false, Ordering::AcqRel);
        let retry = std::mem::take(&mut self.retry_scan);
        if force || dirty || retry {
            self.idle = Idle::default();
        }
        force || renew || dirty || retry || self.watcher.is_none()
    }

    pub fn retry(&mut self) {
        self.retry_scan = true;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, thread};

    fn wait_for_change(changes: &Changes) {
        let start = Instant::now();
        while !changes.notified() {
            assert!(
                start.elapsed() < Duration::from_secs(5),
                "no working-tree notification"
            );
            thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn recursive_notifications_ignore_journals_and_survive_scans() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let nested = root.join("目录");
        let metadata = root.join(".RustSync");
        fs::create_dir_all(&nested).unwrap();
        fs::create_dir_all(&metadata).unwrap();
        let mut changes = Changes::default();
        assert!(changes.begin(&root, false));
        fs::write(metadata.join("index.sqlite3-wal"), "internal").unwrap();
        thread::sleep(Duration::from_millis(120));
        assert!(!changes.begin(&root, false));
        let file = nested.join("a.txt");
        let renamed = nested.join("b.txt");
        fs::write(&file, "one").unwrap();
        wait_for_change(&changes);
        assert!(changes.begin(&root, false));
        // An edit between begin and completion must trigger another scan.
        fs::write(&file, "two").unwrap();
        wait_for_change(&changes);
        assert!(changes.begin(&root, false));
        fs::rename(&file, &renamed).unwrap();
        wait_for_change(&changes);
        assert!(changes.begin(&root, false));
        fs::remove_file(&renamed).unwrap();
        wait_for_change(&changes);
        assert!(changes.begin(&root, false));
        fs::create_dir(nested.join("empty")).unwrap();
        wait_for_change(&changes);
        assert!(changes.begin(&root, false));
    }

    #[test]
    fn idle_deadlines_never_hide_edits_or_periodic_rechecks() {
        let now = Instant::now();
        let mut state = Changes::default();
        for seconds in [3, 6, 12, 24, 24] {
            state.idle.record(3, 0, now);
            assert!(!state.due(true, true, now + Duration::from_secs(seconds - 1)));
            assert!(state.due(true, true, now + Duration::from_secs(seconds)));
        }
        state.signal.dirty.store(true, Ordering::Release);
        assert!(state.due(false, false, now));
        state.signal.dirty.store(false, Ordering::Release);
        state.renew = Some(now);
        assert!(state.due(true, false, now));
        state.renew = None;
        state.idle.record(3, 12, now);
        assert!(state.due(true, true, now + Duration::from_secs(3)));
        state.idle.record(4, 0, now);
        assert!(state.due(true, true, now + Duration::from_secs(3)));
    }

    #[test]
    fn reading_a_file_does_not_reschedule_a_scan() {
        use notify::{
            EventKind,
            event::{AccessKind, AccessMode},
        };
        let root = Path::new("work");
        let event = |kind| Event::new(EventKind::Access(kind)).add_path(root.join("doc"));
        assert!(!relevant(root, &event(AccessKind::Open(AccessMode::Read))));
        assert!(!relevant(root, &event(AccessKind::Close(AccessMode::Read))));
        assert!(relevant(root, &event(AccessKind::Close(AccessMode::Write))));
    }

    #[cfg(all(windows, desktop))]
    #[test]
    fn scheduled_edits_do_not_loop_on_index_writes() {
        use crate::{Desktop, FolderReplica, Receiver, Repository, RepositoryConfig};
        tauri::async_runtime::block_on(async {
            let tmp = tempfile::tempdir().unwrap();
            let root = tmp.path().canonicalize().unwrap();
            let directory = root.join("work");
            fs::create_dir(&directory).unwrap();
            let device = Receiver::open_device(&root.join("state")).unwrap();
            let _node = device
                .start_peer("127.0.0.1:0".parse().unwrap())
                .await
                .unwrap();
            let folder = FolderReplica::open(&device, &directory).unwrap();
            let pairing = folder.create_repository().await.unwrap();
            let repo = Arc::new(Repository::new(
                folder,
                RepositoryConfig {
                    directory: directory.clone(),
                    pairing,
                },
            ));
            let desktop = Desktop {
                settings_path: root.join("settings.json"),
                preferences: Default::default(),
                listener: Default::default(),
                repositories: Default::default(),
                folder_changes: Default::default(),
                startup: tokio::sync::watch::channel(None).0,
            };
            desktop
                .repositories
                .lock()
                .await
                .insert("test".into(), repo.clone());
            repo.sync(false).await.unwrap();
            tokio::time::sleep(Duration::from_millis(150)).await;
            assert!(!repo.changes.lock().unwrap().notified());
            let edit = async {
                // Let the initial timer tick finish before editing.
                tokio::time::sleep(Duration::from_millis(250)).await;
                drop(repo.sync.lock().await);
                fs::write(directory.join("event.txt"), "edited").unwrap();
                loop {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    if repo.folder.cloud_index().unwrap().unwrap().files.len() == 1 {
                        break;
                    }
                }
                let _guard = repo.sync.lock().await;
                assert!(!repo.changes.lock().unwrap().notified());
            };
            tokio::select! {
                _ = crate::schedule_sync(&desktop) => panic!("scheduler exited"),
                result = tokio::time::timeout(Duration::from_secs(10), edit) => result.unwrap(),
            }
        });
    }

    #[test]
    fn fallback_retries_registration_and_force_always_scans() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("missing");
        let mut changes = Changes::default();
        assert!(changes.begin(&root, false));
        assert!(changes.watcher.is_none());
        assert!(changes.begin(&root, false));
        fs::create_dir(&root).unwrap();
        changes.renew = Some(Instant::now());
        assert!(changes.begin(&root, false));
        assert!(!changes.begin(&root, false));
        assert!(changes.begin(&root, true));
        changes.retry();
        assert!(changes.begin(&root, false));
        assert!(!changes.begin(&root, false));
        changes.signal.failed.store(true, Ordering::Release);
        assert!(changes.begin(&root, false));
        assert!(!changes.begin(&root, false));
    }
}
