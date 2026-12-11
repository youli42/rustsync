#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::{path::PathBuf, sync::Mutex};

use rustsync::{
    FolderSyncReport, IndexSnapshot, PeerNode, PublishedShare, Receiver, ShareCodeKind, ShareInfo,
    SharedConnection,
};
use tauri::{
    Manager, State, WebviewWindow, async_runtime,
    ipc::{Channel, Response},
};

#[derive(Default)]
struct PublisherState(async_runtime::Mutex<Option<PublishedShare>>);

#[derive(Default)]
struct DirectFeed(Mutex<Option<async_runtime::JoinHandle<()>>>);

#[derive(Default)]
struct SharedFeed(Mutex<Option<async_runtime::JoinHandle<()>>>);

#[derive(Default)]
struct LocalPeer(async_runtime::Mutex<Option<PeerNode>>);

async fn ensure_peer(receiver: &Receiver, local: &LocalPeer) -> Result<(), String> {
    let mut node = local.0.lock().await;
    if node.is_none() {
        *node = Some(
            receiver
                .start_peer("0.0.0.0:0".parse().expect("valid peer address"))
                .await
                .map_err(|error| format!("{error:#}"))?,
        );
    }
    Ok(())
}

#[tauri::command]
fn watch_direct_peers(
    receiver: State<'_, Receiver>,
    feed: State<'_, DirectFeed>,
    updates: Channel<Vec<String>>,
) -> Result<(), String> {
    let mut task = feed.0.lock().map_err(|error| error.to_string())?;
    if let Some(previous) = task.take() {
        previous.abort();
    }
    let mut peers = receiver.direct_peers();
    *task = Some(async_runtime::spawn(async move {
        loop {
            let active = peers.borrow_and_update().keys().cloned().collect();
            if updates.send(active).is_err() || peers.changed().await.is_err() {
                break;
            }
        }
    }));
    Ok(())
}

#[tauri::command]
fn watch_shared_connections(
    receiver: State<'_, Receiver>,
    feed: State<'_, SharedFeed>,
    updates: Channel<Vec<SharedConnection>>,
) -> Result<(), String> {
    let mut task = feed.0.lock().map_err(|error| error.to_string())?;
    if let Some(previous) = task.take() {
        previous.abort();
    }
    let mut connections = receiver.shared_connections();
    *task = Some(async_runtime::spawn(async move {
        loop {
            let active = connections.borrow_and_update().iter().cloned().collect();
            if updates.send(active).is_err() || connections.changed().await.is_err() {
                break;
            }
        }
    }));
    Ok(())
}

#[tauri::command]
async fn device_id(receiver: State<'_, Receiver>) -> Result<String, String> {
    let receiver = receiver.inner().clone();
    async_runtime::spawn_blocking(move || {
        receiver.device_id().map_err(|error| format!("{error:#}"))
    })
    .await
    .map_err(|error| error.to_string())?
}

#[tauri::command]
async fn list_files(receiver: State<'_, Receiver>) -> Result<Option<IndexSnapshot>, String> {
    let receiver = receiver.inner().clone();
    async_runtime::spawn_blocking(move || receiver.index().map_err(|error| format!("{error:#}")))
        .await
        .map_err(|error| error.to_string())?
}

#[tauri::command]
async fn sync_index(
    receiver: State<'_, Receiver>,
    local: State<'_, LocalPeer>,
    pairing: String,
) -> Result<usize, String> {
    ensure_peer(&receiver, &local).await?;
    receiver
        .sync(&pairing)
        .await
        .map_err(|error| format!("{error:#}"))
}

#[tauri::command]
async fn sync_all_files(
    receiver: State<'_, Receiver>,
    local: State<'_, LocalPeer>,
    pairing: String,
) -> Result<FolderSyncReport, String> {
    ensure_peer(&receiver, &local).await?;
    receiver
        .sync_all(&pairing, None)
        .await
        .map_err(|error| format!("{error:#}"))
}

#[tauri::command]
async fn set_received_predefined_hosts(
    receiver: State<'_, Receiver>,
    pairing: String,
    hosts: Vec<String>,
) -> Result<Vec<String>, String> {
    let receiver = receiver.inner().clone();
    async_runtime::spawn_blocking(move || {
        receiver
            .set_predefined_hosts(&pairing, &hosts)
            .map_err(|error| format!("{error:#}"))
    })
    .await
    .map_err(|error| error.to_string())?
}

#[tauri::command]
async fn get_file(receiver: State<'_, Receiver>, path: String) -> Result<(String, u64), String> {
    receiver
        .get_with_stats(&path)
        .await
        .map(|(saved, bytes)| (saved.display().to_string(), bytes))
        .map_err(|error| format!("{error:#}"))
}

#[tauri::command]
async fn preview_file(receiver: State<'_, Receiver>, path: String) -> Result<Response, String> {
    let receiver = receiver.inner().clone();
    async_runtime::spawn_blocking(move || {
        receiver
            .preview(&path)
            .map(|preview| Response::new(preview.jpeg))
            .map_err(|error| format!("{error:#}"))
    })
    .await
    .map_err(|error| error.to_string())?
}

#[tauri::command]
async fn release_file(receiver: State<'_, Receiver>, path: String) -> Result<u64, String> {
    let receiver = receiver.inner().clone();
    async_runtime::spawn_blocking(move || {
        receiver
            .release(&path)
            .map_err(|error| format!("{error:#}"))
    })
    .await
    .map_err(|error| error.to_string())?
}

#[tauri::command]
async fn index_sizes(receiver: State<'_, Receiver>) -> Result<[u64; 2], String> {
    let receiver = receiver.inner().clone();
    async_runtime::spawn_blocking(move || {
        receiver.index_sizes().map_err(|error| format!("{error:#}"))
    })
    .await
    .map_err(|error| error.to_string())?
}

#[tauri::command]
async fn choose_folder(window: WebviewWindow) -> Result<Option<PathBuf>, String> {
    async_runtime::spawn_blocking(move || {
        rfd::FileDialog::new()
            .set_parent(&window)
            .set_title("选择要发布的文件夹")
            .pick_folder()
    })
    .await
    .map_err(|error| error.to_string())
}

#[tauri::command]
async fn active_share(publisher: State<'_, PublisherState>) -> Result<Option<ShareInfo>, String> {
    let active = publisher.0.lock().await;
    let Some(share) = active.as_ref() else {
        return Ok(None);
    };
    share
        .current_info()
        .await
        .map(Some)
        .map_err(|error| format!("{error:#}"))
}

#[tauri::command]
async fn get_share_code(
    publisher: State<'_, PublisherState>,
    kind: ShareCodeKind,
) -> Result<String, String> {
    let active = publisher.0.lock().await;
    let share = active
        .as_ref()
        .ok_or_else(|| "共享文件夹已停止。".to_owned())?;
    share
        .share_code(kind)
        .await
        .map_err(|error| format!("{error:#}"))
}

#[tauri::command]
async fn set_published_predefined_hosts(
    publisher: State<'_, PublisherState>,
    directory: PathBuf,
    pairing: String,
    hosts: Vec<String>,
) -> Result<Vec<String>, String> {
    let mut active = publisher.0.lock().await;
    let share = active
        .as_mut()
        .filter(|share| share.info().directory == directory && share.info().pairing == pairing)
        .ok_or_else(|| "共享文件夹已切换或停止。".to_owned())?;
    share
        .set_predefined_hosts(&hosts)
        .map_err(|error| format!("{error:#}"))
}

#[tauri::command]
async fn start_share(
    receiver: State<'_, Receiver>,
    publisher: State<'_, PublisherState>,
    directory: PathBuf,
    bind: String,
    kind: ShareCodeKind,
) -> Result<(ShareInfo, String), String> {
    if !directory.is_absolute() {
        return Err("请选择或输入文件夹的完整路径。".into());
    }
    let bind = bind
        .trim()
        .parse()
        .map_err(|_| "监听地址应为 IP:端口，例如 192.168.1.20:48222。")?;
    let mut active = publisher.0.lock().await;
    if active.is_some() {
        return Err("请先停止当前发布。".into());
    }
    let share = receiver
        .create_share(&directory, bind)
        .await
        .map_err(|error| format!("{error:#}"))?;
    let code = match share.share_code(kind).await {
        Ok(code) => code,
        Err(error) => {
            let _ = share.stop().await;
            return Err(format!("{error:#}"));
        }
    };
    let info = share.info().clone();
    *active = Some(share);
    Ok((info, code))
}

#[tauri::command]
async fn stop_share(publisher: State<'_, PublisherState>) -> Result<(), String> {
    let mut active = publisher.0.lock().await;
    if let Some(share) = active.take() {
        share.stop().await.map_err(|error| format!("{error:#}"))?;
    }
    Ok(())
}

fn main() {
    tauri::Builder::default()
        .manage(PublisherState::default())
        .manage(DirectFeed::default())
        .manage(SharedFeed::default())
        .manage(LocalPeer::default())
        .setup(|app| {
            let state = match std::env::var_os("RUSTSYNC_STATE_DIR") {
                Some(path) => path.into(),
                None => app.path().app_local_data_dir()?,
            };
            let receiver = Receiver::open(&state)?;
            app.manage(receiver.clone());
            let handle = app.handle().clone();
            async_runtime::spawn(async move {
                if let Err(error) = ensure_peer(&receiver, &handle.state::<LocalPeer>()).await {
                    eprintln!("Could not start the peer listener: {error}");
                }
            });
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            device_id,
            watch_direct_peers,
            watch_shared_connections,
            list_files,
            sync_index,
            sync_all_files,
            set_received_predefined_hosts,
            get_file,
            preview_file,
            release_file,
            index_sizes,
            choose_folder,
            active_share,
            get_share_code,
            set_published_predefined_hosts,
            start_share,
            stop_share
        ])
        .run(tauri::generate_context!())
        .expect("start RustSync desktop");
}
