//! Repository-scoped coordination of library writes and changes to access.
use super::{Desktop, Repository, authorize};
use std::sync::Arc;
use tokio::sync::OwnedMutexGuard;

pub(super) const LIBRARY_ID: &str = "org.rustsync.library";

pub(crate) struct ChangeGuard<'a> {
    _change: tokio::sync::MutexGuard<'a, ()>,
    _writes: Vec<OwnedMutexGuard<()>>,
}

// Management still serializes changes to the registry. Never wait for a
// publisher under that global lock: another repository must remain usable.
// Retry the selection because a repository can be replaced during the wait.
async fn change_guard(desktop: &Desktop, affected: impl Fn(&str) -> bool) -> ChangeGuard<'_> {
    // The registry is a BTreeMap. Keep the same ID order as publication().
    let selection = async || {
        desktop
            .repositories
            .lock()
            .await
            .iter()
            .filter(|(id, _)| affected(id))
            .map(|(_, repo)| repo.library_writes.clone())
            .collect::<Vec<_>>()
    };
    loop {
        let gates = selection().await;
        let mut writes = Vec::with_capacity(gates.len());
        for gate in &gates {
            writes.push(gate.clone().lock_owned().await);
        }
        let change = desktop.folder_changes.lock().await;
        if gates
            .iter()
            .map(Arc::as_ptr)
            .eq(selection().await.iter().map(Arc::as_ptr))
        {
            return ChangeGuard {
                _change: change,
                _writes: writes,
            };
        }
    }
}

pub(crate) async fn repository_change<'a>(desktop: &'a Desktop, id: &str) -> ChangeGuard<'a> {
    change_guard(desktop, |key| key == id).await
}

pub(crate) async fn plugin_change<'a>(
    desktop: &'a Desktop,
    request: &rustsync::plugins::Request,
) -> ChangeGuard<'a> {
    use rustsync::plugins::Request;
    change_guard(desktop, |id| match request {
        Request::Set { plugin, repo, .. } => {
            plugin == LIBRARY_ID && repo.as_deref().is_none_or(|r| r == id)
        }
        Request::Toggle { plugin, .. } | Request::Remove { plugin } => plugin == LIBRARY_ID,
        _ => false,
    })
    .await
}

// Acquire both ends of a progress write in the same order on every device.
// Move the guards into the blocking job so cancellation cannot unlock a commit
// that is still running. Check the captured registration after queueing.
pub(super) async fn publication<const N: usize>(
    desktop: &Desktop,
    mut repositories: [(&str, &Arc<Repository>); N],
) -> Result<Vec<OwnedMutexGuard<()>>, String> {
    repositories.sort_unstable_by_key(|(id, _)| *id);
    let mut guards = Vec::with_capacity(repositories.len());
    for (_, repo) in &repositories {
        guards.push(repo.library_writes.clone().lock_owned().await);
    }
    for (id, repo) in &repositories {
        if !Arc::ptr_eq(repo, &desktop.repository(id).await?) {
            return Err("作品仓库已变化".into());
        }
        authorize(desktop, id)?;
    }
    Ok(guards)
}

#[cfg(all(test, desktop))]
mod tests {
    use super::*;
    use crate::{FolderReplica, Receiver, async_runtime, change_pause, library::with_metadata};
    use rustsync::plugins::Request;
    use std::time::Duration;
    use tokio::time::timeout;

    fn permission(id: &str, enabled: bool) -> Request {
        Request::Set {
            plugin: LIBRARY_ID.into(),
            repo: Some(id.into()),
            enabled: Some(enabled),
            values: None,
        }
    }

    fn toggle(desktop: &Desktop, id: &str, enabled: bool) {
        desktop
            .preferences
            .lock()
            .unwrap()
            .plugins
            .apply(permission(id, enabled), &[])
            .unwrap();
    }

    async fn repositories() -> (tempfile::TempDir, Arc<Desktop>) {
        let tmp = tempfile::tempdir().unwrap();
        let device = Receiver::open_device(&tmp.path().join("device")).unwrap();
        let desktop = Arc::new(Desktop {
            settings_path: tmp.path().join("desktop.json"),
            preferences: Default::default(),
            listener: Default::default(),
            repositories: Default::default(),
            folder_changes: Default::default(),
            startup: tokio::sync::watch::channel(Some(Vec::new())).0,
        });
        for id in ["A", "B"] {
            let root = tmp.path().join(id);
            std::fs::create_dir(&root).unwrap();
            let folder = FolderReplica::open(&device, &root).unwrap();
            folder.initialize_files().unwrap();
            let pairing = folder.create_repository().await.unwrap();
            desktop
                .register_folder(id.into(), folder, pairing)
                .await
                .unwrap();
            toggle(&desktop, id, true);
        }
        (tmp, desktop)
    }

    #[test]
    fn a_blocked_write_and_queued_pause_leave_other_repositories_usable() {
        async_runtime::block_on(async {
            let (_tmp, desktop) = repositories().await;
            let (entered, started) = tokio::sync::oneshot::channel();
            let (release, resume) = std::sync::mpsc::channel();
            let writer = desktop.clone();
            let task = async_runtime::spawn(async move {
                with_metadata(&writer, "A", true, move |_| {
                    entered.send(()).unwrap();
                    resume.recv_timeout(Duration::from_secs(15)).unwrap();
                    Ok(())
                })
                .await
            });
            started.await.unwrap();
            let mut pause = Box::pin(change_pause(&desktop, "A", true));
            assert!(
                timeout(Duration::from_millis(50), &mut pause)
                    .await
                    .is_err()
            );
            assert!(desktop.folder_changes.try_lock().is_ok());
            timeout(Duration::from_secs(5), async {
                with_metadata(&desktop, "B", true, |folder| {
                    folder
                        .prepare_reading(
                            "media.json",
                            None,
                            "小说",
                            "563bcda0-0000-4000-8000-000000000001",
                            None,
                        )
                        .map_err(crate::message)
                })
                .await
                .unwrap();
                let request = permission("B", false);
                let change = plugin_change(&desktop, &request).await;
                toggle(&desktop, "B", false);
                drop(change);
                assert!(authorize(&desktop, "B").is_err());
                change_pause(&desktop, "B", true).await.unwrap();
            })
            .await
            .unwrap();
            release.send(()).unwrap();
            task.await.unwrap().unwrap();
            pause.await.unwrap();
            assert_eq!(
                with_metadata(&desktop, "A", true, |_| Ok(()))
                    .await
                    .unwrap_err(),
                "此仓库已暂停，请先恢复同步"
            );
        });
    }

    #[test]
    fn queued_writes_recheck_permission_and_repository_identity() {
        async_runtime::block_on(async {
            let (_tmp, desktop) = repositories().await;
            let request = permission("A", false);
            let changing = plugin_change(&desktop, &request).await;
            let mut write = Box::pin(with_metadata(&desktop, "A", true, |_| Ok(())));
            assert!(
                timeout(Duration::from_millis(50), &mut write)
                    .await
                    .is_err()
            );
            toggle(&desktop, "A", false);
            drop(changing);
            assert_eq!(write.await.unwrap_err(), "此仓库未启用媒体库");

            toggle(&desktop, "A", true);
            let removing = repository_change(&desktop, "A").await;
            let mut write = Box::pin(with_metadata(&desktop, "A", true, |_| Ok(())));
            assert!(
                timeout(Duration::from_millis(50), &mut write)
                    .await
                    .is_err()
            );
            let replacement = desktop.repositories.lock().await.remove("B").unwrap();
            desktop
                .repositories
                .lock()
                .await
                .insert("A".into(), replacement);
            drop(removing);
            assert_eq!(write.await.unwrap_err(), "作品仓库已变化");
        });
    }

    #[test]
    fn paused_reads_discard_results_if_access_was_revoked() {
        async_runtime::block_on(async {
            let (_tmp, desktop) = repositories().await;
            change_pause(&desktop, "A", true).await.unwrap();
            let during = desktop.clone();
            let result = with_metadata(&desktop, "A", false, move |_| {
                let _guard = during.folder_changes.try_lock().unwrap();
                toggle(&during, "A", false);
                Ok("private metadata")
            })
            .await;
            assert_eq!(result.unwrap_err(), "此仓库未启用媒体库");
        });
    }

    #[test]
    fn progress_protects_both_repositories_until_publication_finishes() {
        async_runtime::block_on(async {
            let (_tmp, desktop) = repositories().await;
            let a = desktop.repository("A").await.unwrap();
            let b = desktop.repository("B").await.unwrap();
            let guards = publication(&desktop, [("B", &b), ("A", &a)]).await.unwrap();
            assert!(a.library_writes.try_lock().is_err());
            assert!(b.library_writes.try_lock().is_err());
            let request = Request::Toggle {
                plugin: LIBRARY_ID.into(),
                enabled: false,
            };
            let mut revoke = Box::pin(plugin_change(&desktop, &request));
            assert!(
                timeout(Duration::from_millis(50), &mut revoke)
                    .await
                    .is_err()
            );
            assert!(desktop.folder_changes.try_lock().is_ok());
            drop(guards);
            drop(timeout(Duration::from_secs(2), revoke).await.unwrap());
        });
    }
}
