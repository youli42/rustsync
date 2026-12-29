use super::super::{FolderReplica, Preferences, Receiver, Repository};
use jni::{
    JNIEnv,
    objects::{JObject, JString},
};
use std::{
    fs,
    path::Path,
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};
use tokio::sync::Mutex;

static UI: AtomicBool = AtomicBool::new(false);
static OWNER: Mutex<()> = Mutex::const_new(());
static STOP: AtomicBool = AtomicBool::new(false);

// Do not run two listeners or scan the same directories when the user opens
// the app during a scheduled job. Never wait on the Android main thread.
pub(crate) async fn take_over() {
    UI.store(true, Ordering::Release);
    drop(OWNER.lock().await);
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rustsync_mobile_SyncJob_cancel(_: JNIEnv, _: JObject) {
    STOP.store(true, Ordering::Release);
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rustsync_mobile_SyncJob_sync(
    mut env: JNIEnv,
    _: JObject,
    state: JString,
    shared: JString,
) -> i32 {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _guard = OWNER.try_lock().ok()?;
        if UI.load(Ordering::Acquire) {
            return Some(0);
        }
        STOP.store(false, Ordering::Release);
        let state: String = env.get_string(&state).ok()?.into();
        let shared: String = env.get_string(&shared).ok()?.into();
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .ok()?;
        runtime.block_on(async {
            let work = run(Path::new(&state), Path::new(&shared));
            tokio::select! {
                result = Box::pin(work) => result,
                _ = tokio::time::sleep(Duration::from_secs(240)) => None,
                _ = async {
                    while !STOP.load(Ordering::Acquire) && !UI.load(Ordering::Acquire) {
                        tokio::time::sleep(Duration::from_millis(200)).await;
                    }
                } => Some(0)
            }
        })
    }))
    .ok()
    .flatten()
    .unwrap_or(-1)
}

async fn run(state: &Path, shared: &Path) -> Option<i32> {
    let prefs: Preferences =
        serde_json::from_slice(&fs::read(state.join("desktop.json")).ok()?).ok()?;
    let receiver = Receiver::open_device(state).ok()?;
    receiver.set_direct_hosts(&prefs.hosts).ok()?;
    receiver.configure_relay(prefs.relay, prefs.relay_kib);
    receiver.set_device_name(prefs.name);
    let listener = receiver.start_peer(prefs.bind).await.ok()?;
    let mut repos = Vec::new();
    let mut failed = false;
    for (id, config) in prefs.repositories {
        let dir = &config.directory;
        if prefs.removals.contains_key(&id)
            || Receiver::repository_id(&config.pairing).ok().as_ref() != Some(&id)
            || prefs.paused.contains(&id)
            || !dir.is_dir()
            || !dir.canonicalize().is_ok_and(|p| p == *dir)
        {
            continue;
        }
        if dir.parent() != Some(state.join("Sync").as_path())
            && (shared.as_os_str().is_empty() || super::validate_shared(shared, dir).is_err())
        {
            continue;
        }
        let Ok(folder) = FolderReplica::restore_async(&receiver, dir, Some(&config.pairing)).await
        else {
            failed = true;
            continue;
        };
        if STOP.load(Ordering::Acquire) || UI.load(Ordering::Acquire) {
            return Some(0);
        }
        if !matches!(folder.pending_storage(), Ok(None)) {
            continue;
        }
        repos.push(Repository::new(folder, config));
    }
    // Keep the listener and registrations alive across both passes. A peer
    // may only publish its pending edits after noticing our reconnection.
    for repo in &repos {
        let _ = Box::pin(repo.sync(false)).await;
    }
    if !repos.is_empty() {
        tokio::time::sleep(Duration::from_secs(8)).await;
    }
    let mut count = 0;
    for repo in &repos {
        if let Ok(report) = Box::pin(repo.sync(false)).await {
            if report.peers.succeeded > 0 {
                count += 1;
            }
        } else {
            failed = true;
        }
    }
    for repo in repos {
        let registration = repo.registration.lock().unwrap().take();
        if let Some(registration) = registration {
            registration.stop().await.ok()?;
        }
    }
    listener.stop().await.ok()?;
    (!failed).then_some(count)
}
