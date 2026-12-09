#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::{path::PathBuf, sync::Mutex};

use rustsync::{IndexSnapshot, PublishedShare, Receiver, ShareInfo};
use tauri::{
    Manager, State, WebviewWindow, async_runtime,
    ipc::{Channel, Response},
};

#[derive(Default)]
struct PublisherState(async_runtime::Mutex<Option<PublishedShare>>);

#[derive(Default)]
struct DirectFeed(Mutex<Option<async_runtime::JoinHandle<()>>>);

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
async fn sync_index(receiver: State<'_, Receiver>, pairing: String) -> Result<usize, String> {
    receiver
        .sync(&pairing)
        .await
        .map_err(|error| format!("{error:#}"))
}

#[tauri::command]
async fn get_file(receiver: State<'_, Receiver>, path: String) -> Result<String, String> {
    receiver
        .get(&path)
        .await
        .map(|saved| saved.display().to_string())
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
    Ok(active.as_ref().map(|share| share.info().clone()))
}

#[tauri::command]
async fn start_share(
    receiver: State<'_, Receiver>,
    publisher: State<'_, PublisherState>,
    directory: PathBuf,
    bind: String,
    allowed: Vec<String>,
) -> Result<ShareInfo, String> {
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
        .start_share(&directory, bind, &allowed)
        .await
        .map_err(|error| format!("{error:#}"))?;
    let info = share.info().clone();
    *active = Some(share);
    Ok(info)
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
        .setup(|app| {
            let state = match std::env::var_os("RUSTSYNC_STATE_DIR") {
                Some(path) => path.into(),
                None => app.path().app_local_data_dir()?,
            };
            app.manage(Receiver::open(&state)?);
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            device_id,
            watch_direct_peers,
            list_files,
            sync_index,
            get_file,
            preview_file,
            release_file,
            index_sizes,
            choose_folder,
            active_share,
            start_share,
            stop_share
        ])
        .run(tauri::generate_context!())
        .expect("start RustSync desktop");
}
