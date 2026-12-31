use super::*;
use axum::{
    Json, Router,
    extract::{Path as Route, Request, State as App},
    http::{StatusCode, header},
    middleware::{self, Next},
    response::{
        IntoResponse, Response as Http, Sse,
        sse::{Event, KeepAlive},
    },
    routing::{get, post},
};
use serde_json::{Value, json};
use tokio_stream::{StreamExt, wrappers::WatchStream};

pub(super) fn routers(server: Arc<Server>) -> (Router, Router) {
    let api = Router::new()
        .route("/api/{command}", post(invoke))
        .route("/events", get(events))
        .with_state(server.clone());
    let web = api
        .clone()
        .route_layer(middleware::from_fn_with_state(server.clone(), authorize))
        // HTML media elements cannot send the management bearer header.
        // This endpoint accepts only a temporary random capability for one open media file.
        .route("/plugin-media/{token}", get(plugin_media))
        .route("/session", post(portable::session).with_state(server))
        .fallback(get(asset))
        .layer(middleware::from_fn(headers));
    (api, web)
}

async fn plugin_media(Route(token): Route<String>, req: Request) -> Http {
    let (parts, _) = req.into_parts();
    tokio::task::spawn_blocking(move || {
        rustsync::plugin_io::media(&token, &parts.method, &parts.headers)
            .map(axum::body::Body::from)
    })
    .await
    .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

async fn headers(req: Request, next: Next) -> Http {
    let mut res = next.run(req).await;
    let h = res.headers_mut();
    h.insert(header::CACHE_CONTROL, "no-store".parse().unwrap());
    h.insert(header::X_CONTENT_TYPE_OPTIONS, "nosniff".parse().unwrap());
    h.insert(header::CONTENT_SECURITY_POLICY,"default-src 'self'; script-src 'self' 'wasm-unsafe-eval'; worker-src 'self'; style-src 'self' 'unsafe-inline'; img-src 'self' blob: data:; media-src 'self' blob:; object-src 'none'; frame-ancestors 'none'; base-uri 'none'; form-action 'none'".parse().unwrap());
    res
}

async fn authorize(App(server): App<Arc<Server>>, req: Request, next: Next) -> Http {
    let supplied = req
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|h| h.to_str().ok())
        .and_then(|s| s.strip_prefix("Bearer "))
        .unwrap_or("");
    if blake3::hash(supplied.as_bytes()) != blake3::hash(server.token.as_bytes()) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    next.run(req).await
}

static UI: include_dir::Dir<'_> = include_dir::include_dir!("$CARGO_MANIFEST_DIR/desktop-ui");
async fn asset(uri: axum::http::Uri) -> Http {
    let path = match uri.path() {
        "/" => "index.html",
        "/favicon.ico" => return StatusCode::NO_CONTENT.into_response(),
        p => p.trim_start_matches('/'),
    };
    if path
        .split('/')
        .any(|s| s.starts_with('.') || s.contains('\\'))
    {
        return StatusCode::NOT_FOUND.into_response();
    }
    let Some(file) = UI.get_file(path) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let mime = match path.rsplit('.').next().unwrap_or("") {
        "html" => "text/html; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "js" | "mjs" => "text/javascript; charset=utf-8",
        "woff2" => "font/woff2",
        "txt" => "text/plain; charset=utf-8",
        _ => return StatusCode::NOT_FOUND.into_response(),
    };
    ([(header::CONTENT_TYPE, mime)], file.contents()).into_response()
}

async fn events(App(server): App<Arc<Server>>) -> impl IntoResponse {
    let peers = WatchStream::new(server.device.direct_peers())
        .map(|p| ("watch_direct_peers", json!(p.keys().collect::<Vec<_>>())));
    let links = WatchStream::new(server.device.shared_connections())
        .map(|p| ("watch_shared_connections", json!(p)));
    Sse::new(
        peers
            .merge(links)
            .map(|data| Event::default().json_data(data)),
    )
    .keep_alive(KeepAlive::default())
}

async fn invoke(
    App(server): App<Arc<Server>>,
    Route(cmd): Route<String>,
    Json(args): Json<Value>,
) -> Http {
    if !args.is_object() {
        return (StatusCode::BAD_REQUEST, "需要 JSON 对象").into_response();
    }
    match Box::pin(dispatch(&server, &cmd, args)).await {
        Ok(res) => res,
        Err(error) => (StatusCode::BAD_REQUEST, error).into_response(),
    }
}

fn host_status() -> Value {
    let mem = fs::read_to_string("/proc/meminfo").unwrap_or_default();
    let bytes = |key: &str| {
        mem.lines().find_map(|line| {
            line.strip_prefix(key)?
                .split_whitespace()
                .next()?
                .parse::<u64>()
                .ok()?
                .checked_mul(1024)
        })
    };
    let load = fs::read_to_string("/proc/loadavg")
        .ok()
        .and_then(|v| v.split_whitespace().next()?.parse::<f64>().ok());
    json!({
        "load_1m":load,
        "cpus":std::thread::available_parallelism().ok(),
        "memory_available":bytes("MemAvailable:"),
        "memory_total":bytes("MemTotal:"),
    })
}

async fn status(s: &Server) -> Result<Value, String> {
    let mut folders = vec![];
    let repos = {
        let repos = s.desktop.repositories.lock().await;
        let prefs = s.desktop.preferences.lock().unwrap();
        for (id, join) in &prefs.pending {
            let progress = join.progress.lock().unwrap();
            folders.push(json!({
                "id": id, "directory": join.directory, "mode": join.mode,
                "paused": prefs.paused.contains(id), "busy": progress.task.is_some(),
                "pending": true, "join_error": progress.error,
            }));
        }
        for (id, c) in &prefs.repositories {
            if !repos.contains_key(id) {
                folders.push(json!({"id":id,"directory":c.directory,"offline":true}));
            }
        }
        repos.clone()
    };
    for (id, repo) in repos {
        if let Err(error) = repo.config.volume.verify(&repo.folder.directory, false) {
            folders.push(
                json!({"id":id,"directory":repo.folder.directory,"offline":true,"error":error}),
            );
            continue;
        }
        folders.push(json!({
            "storage_error":repo.config.volume.verify(&repo.folder.directory,true).err(),
            "id": id, "directory": repo.folder.directory,
            "paused": repo.paused(), "busy": repo.sync.try_lock().is_err(),
            "mode": repo.folder.sync_mode().map_err(message)?,
            "last_run": *repo.last_run.lock().unwrap(),
        }));
    }
    Ok(json!({
        "device": s.device.device_id().map_err(message)?,
        "root": s.desktop.root,
        "storage":s.desktop.storage_status()?,
        "host": host_status(),
        "free_bytes": free_bytes(&s.desktop.root)?,
        "repositories": folders,
        "issues": startup_issues(State(&s.desktop)).await?,
        "network": network_settings(State(&s.desktop)).await?,
    }))
}

async fn dispatch(s: &Server, cmd: &str, mut args: Value) -> Result<Http, String> {
    let d = &s.desktop;
    let r = &s.device;
    if let Some(name) = args["id"].as_str() {
        let prefs = d.preferences.lock().unwrap();
        if !prefs.repositories.contains_key(name) && !prefs.pending.contains_key(name) {
            let mut matches = prefs
                .repositories
                .iter()
                .map(|(id, repo)| (id, &repo.directory))
                .chain(prefs.pending.iter().map(|(id, join)| (id, &join.directory)))
                .filter(|(_, dir)| dir.file_name().is_some_and(|n| n == name));
            if let Some((id, _)) = matches.next() {
                if matches.next().is_some() {
                    return Err("存在同名共享，请使用完整仓库 ID".into());
                }
                args["id"] = json!(id);
            }
        }
    }
    macro_rules! arg {
        ($key:literal) => {
            serde_json::from_value(args[$key].take()).map_err(|e| format!("{}: {e}", $key))?
        };
    }
    if matches!(cmd, "download_file" | "pin_paths" | "refresh_index_only") {
        let repo = d
            .repository(args["id"].as_str().ok_or("缺少共享 ID")?)
            .await?;
        repo.config.volume.verify(&repo.folder.directory, true)?;
    }
    if matches!(cmd, "start_share" | "join_share" | "migrate_share") {
        let path: PathBuf = arg!("directory");
        storage::relative(&path)?;
        if args["disk"].is_null() {
            args["directory"] = json!(path);
        } else {
            let disk: PathBuf = arg!("disk");
            if !storage::available(d, &disk)? {
                return Err("所选存储盘不可用".into());
            }
            args["directory"] = json!(disk.join(path));
        }
    }
    let value = match cmd {
        "list_directories" | "create_directory" => {
            let request = serde_json::from_value(args).map_err(message)?;
            storage::picker::browse(d, request, cmd == "create_directory").await?
        }
        "set_location" => {
            d.set_location(arg!("disk"), arg!("directory"), arg!("reserve"))
                .await?;
            d.storage_status()?
        }
        "migrate_share" => {
            storage::migrate(d, r, arg!("id"), arg!("directory")).await?;
            Value::Null
        }
        "status" => status(s).await?,
        "devices" => {
            json!({"direct":r.direct_peers().borrow().keys().collect::<Vec<_>>(),"connections":*r.shared_connections().borrow()})
        }
        "configure_listener" => {
            let addr: SocketAddr = arg!("bind");
            if addr.ip() != s.bind_ip || addr.port() < 1024 {
                return Err("请保留服务绑定地址并选择非特权端口".into());
            }
            configure_listener(State(d), State(r), addr).await?;
            Value::Null
        }
        "refresh_index_only" => {
            let id: String = arg!("id");
            let repo = d.repository(&id).await?;
            let _guard = repo.mutation_guard().await?;
            repo.folder
                .sync_index_only(&repo.config.pairing)
                .await
                .map_err(message)?;
            Value::Null
        }
        "open_file" => {
            let id: String = arg!("id");
            let path: String = arg!("path");
            let repo = d.repository(&id).await?;
            let file = tokio::task::spawn_blocking(move || repo.folder.open_download(&path))
                .await
                .map_err(message)?
                .map_err(message)?;
            let f = tokio::fs::File::from_std(file);
            let body = axum::body::Body::from_stream(tokio_util::io::ReaderStream::new(f));
            return Ok((
                [
                    (header::CONTENT_TYPE, "application/octet-stream"),
                    (header::CONTENT_DISPOSITION, "attachment"),
                ],
                body,
            )
                .into_response());
        }
        "network_settings" => json!(Box::pin(network_settings(State(d))).await?),
        "save_device" => json!(save_device(
            State(d),
            State(r),
            arg!("name"),
            arg!("hosts"),
            arg!("relay"),
            arg!("relayKib")
        )?),
        "is_android" => json!(is_android()),
        "device_id" => json!(device_id(State(r))?),
        "transfer_status" => json!(transfer_status(State(r))),
        "invitation_mode" => json!(invitation_mode(arg!("pairing")).await?),
        "invitation_preview" => json!(invitation_preview(arg!("pairing")).await?),
        "list_folders" => json!(Box::pin(list_folders(State(d))).await?),
        "forget_peer" => json!(forget_peer(State(d), arg!("id"), arg!("device")).await?),
        "set_sync_paused" => {
            json!(Box::pin(set_sync_paused(State(d), arg!("id"), arg!("paused"))).await?)
        }
        "sync_folder" => json!(Box::pin(sync_folder(State(d), arg!("id"))).await?),
        "join_share" => json!(
            Box::pin(join_share(
                State(d),
                State(r),
                arg!("pairing"),
                arg!("directory"),
                arg!("mode"),
                arg!("storage"),
                arg!("confirmed")
            ))
            .await?
        ),
        "set_backup_deleted" => {
            json!(Box::pin(set_backup_deleted(State(d), arg!("id"), arg!("enabled"))).await?)
        }
        "set_sync_mode" => {
            json!(Box::pin(set_sync_mode(State(d), arg!("id"), arg!("mode"))).await?)
        }
        "card_thumbnail" => {
            return Ok(Box::pin(card_thumbnail(State(d), arg!("id"), arg!("path")))
                .await?
                .0
                .into_response());
        }
        "preview_text" => json!(Box::pin(preview_text(State(d), arg!("id"), arg!("path"))).await?),
        "preview_video" => {
            return Ok(Box::pin(preview_video(State(d), arg!("id"), arg!("path")))
                .await?
                .0
                .into_response());
        }
        "preview_wav" => {
            return Ok(Box::pin(preview_wav(State(d), arg!("id"), arg!("path")))
                .await?
                .0
                .into_response());
        }
        "preview_file" => {
            return Ok(Box::pin(preview_file(State(d), arg!("id"), arg!("path")))
                .await?
                .0
                .into_response());
        }
        "cancel_download" => json!(
            Box::pin(cancel_download(
                State(d),
                arg!("id"),
                arg!("path"),
                arg!("queued")
            ))
            .await?
        ),
        "download_file" => json!(
            Box::pin(download_file(
                State(d),
                arg!("id"),
                arg!("path"),
                arg!("inherit")
            ))
            .await?
        ),
        "pin_paths" => json!(Box::pin(pin_paths(State(d), arg!("id"), arg!("paths"))).await?),
        "set_availability" => json!(
            Box::pin(set_availability(
                State(d),
                arg!("id"),
                arg!("path"),
                arg!("availability"),
                arg!("deferDownloads")
            ))
            .await?
        ),
        "verify_local_blocks" => json!(Box::pin(verify_local_blocks(State(d), arg!("id"))).await?),
        "local_snapshots" => json!(
            Box::pin(local_snapshots(
                State(d),
                arg!("id"),
                arg!("trash"),
                arg!("before")
            ))
            .await?
        ),
        "compare_snapshots" => json!(
            Box::pin(compare_snapshots(
                State(d),
                State(&s.cache),
                arg!("id"),
                arg!("base"),
                arg!("target")
            ))
            .await?
        ),
        "comparison_page" => json!(
            Box::pin(comparison_page(
                State(d),
                State(&s.cache),
                arg!("id"),
                arg!("generation"),
                arg!("offset")
            ))
            .await?
        ),
        "snapshot_entries" => json!(
            Box::pin(snapshot_entries(
                State(d),
                arg!("id"),
                arg!("snapshot"),
                arg!("after")
            ))
            .await?
        ),
        "change_snapshot" => json!(
            Box::pin(change_snapshot(
                State(d),
                arg!("id"),
                arg!("action"),
                arg!("snapshot"),
                arg!("selection")
            ))
            .await?
        ),
        "version_timeline" => json!(
            Box::pin(version_timeline(
                State(d),
                arg!("id"),
                arg!("path"),
                arg!("anchor")
            ))
            .await?
        ),
        "version_document" => json!(
            Box::pin(version_document(
                State(d),
                arg!("id"),
                arg!("path"),
                arg!("version"),
                arg!("working")
            ))
            .await?
        ),
        "local_versions" => json!(
            Box::pin(local_versions(
                State(d),
                arg!("id"),
                arg!("action"),
                arg!("version"),
                arg!("before"),
                arg!("path"),
                arg!("expected"),
                arg!("head")
            ))
            .await?
        ),
        "storage_options" => json!(Box::pin(storage_options(State(d), arg!("id"))).await?),
        "plugin_open" => json!(
            Box::pin(plugin_open(
                State(d),
                arg!("plugin"),
                arg!("id"),
                arg!("path")
            ))
            .await?
        ),
        "plugin_read" => {
            return Ok(Box::pin(plugin_read(arg!("token"), arg!("request")))
                .await?
                .0
                .into_response());
        }
        "plugin_close" => {
            plugin_close(arg!("token"));
            Value::Null
        }
        "plugin_manager" => Box::pin(plugin_manager(State(d), arg!("request"))).await?,
        "service_plugins" => json!(service_plugins(State(d), arg!("id"))),
        "service_command" => {
            Box::pin(service_command(
                State(d),
                arg!("id"),
                arg!("plugin"),
                arg!("change"),
            ))
            .await?
        }
        "rebuild_storage" => json!(
            Box::pin(rebuild_storage(
                State(d),
                arg!("id"),
                arg!("target"),
                arg!("confirmed")
            ))
            .await?
        ),
        "save_storage_options" => {
            json!(Box::pin(save_storage_options(State(d), arg!("id"), arg!("options"))).await?)
        }
        "delete_everywhere" => json!(
            Box::pin(delete_everywhere(
                State(d),
                arg!("id"),
                arg!("paths"),
                arg!("expected"),
                arg!("revision")
            ))
            .await?
        ),
        "rename_entry" => json!(
            Box::pin(rename_entry(
                State(d),
                arg!("id"),
                arg!("path"),
                arg!("name")
            ))
            .await?
        ),
        "index_sizes" => json!(Box::pin(index_sizes(State(d), arg!("id"))).await?),
        "start_share" => json!(
            Box::pin(start_share(
                State(d),
                State(r),
                arg!("directory"),
                arg!("mode"),
                arg!("storage"),
                arg!("confirmed")
            ))
            .await?
        ),
        "get_share_code" => {
            json!(Box::pin(get_share_code(State(d), arg!("id"), arg!("kind"))).await?)
        }
        "delete_repository" => json!(
            Box::pin(delete_repository(
                State(d),
                arg!("id"),
                arg!("directory"),
                arg!("confirmed")
            ))
            .await?
        ),
        "stop_share" => {
            json!(Box::pin(stop_share(State(d), arg!("id"), arg!("pendingOnly"))).await?)
        }
        "stale_folders" => json!(stale_folders(State(d)).await?),
        "forget_stale" => {
            json!(forget_stale(State(d), arg!("id"), arg!("directory"), arg!("confirmed")).await?)
        }
        "startup_issues" => json!(Box::pin(startup_issues(State(d))).await?),
        _ => return Err("未知操作".into()),
    };
    Ok(Json(value).into_response())
}
