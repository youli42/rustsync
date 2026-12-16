//! The CLI connects over a private Unix socket. The HTTPS listener exposes the
//! same router after bearer authentication. Only the daemon owns the peer.
mod api;
mod cli;
pub(super) use cli::{Service, run};

mod async_runtime {
    pub use tokio::{sync::Mutex, task::spawn_blocking};
}
#[path = "../../src-tauri/src/preview.rs"]
mod preview;
use anyhow::{Context, ensure};
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use tokio::net::UnixListener;

struct State<'a, T>(&'a T);
impl<T> std::ops::Deref for State<'_, T> {
    type Target = T;
    fn deref(&self) -> &T {
        self.0
    }
}
struct Response(Vec<u8>);
impl Response {
    fn new(data: Vec<u8>) -> Self {
        Self(data)
    }
}
include!("../control.rs");

#[derive(Serialize)]
struct SyncOutcome {
    peers: Option<rustsync::PeerSync>,
    finished_at: String,
    error: Option<String>,
}

struct Server {
    desktop: Desktop,
    device: Receiver,
    cache: async_runtime::Mutex<ComparisonCache>,
    token: String,
    bind_ip: std::net::IpAddr,
}

fn free_bytes(root: &Path) -> Result<u64, String> {
    let v = rustix::fs::statvfs(root).map_err(message)?;
    Ok(v.f_bavail.saturating_mul(v.f_frsize))
}
fn check_space(root: &Path) -> Result<(), String> {
    if free_bytes(root)? < 3 * 1024 * 1024 * 1024 {
        return Err("可用空间不足 3 GiB，暂停本轮同步".into());
    }
    Ok(())
}

// Only direct children of the administrator's data root can be shared.
// Never follow a symlink or silently recreate a missing repository on boot.
fn server_directory(root: &Path, path: &Path, create: bool) -> Result<PathBuf, String> {
    let relative = path.strip_prefix(root).unwrap_or(path);
    let name = relative.to_str().ok_or("目录名必须为 UTF-8")?;
    if name.trim().is_empty()
        || name.starts_with('.')
        || name.contains(['/', '\\', ':'])
        || name.chars().any(char::is_control)
    {
        return Err(format!("请输入 {} 下的单个文件夹名", root.display()));
    }
    let dir = root.join(relative);
    if create {
        check_space(root)?;
        if let Err(e) = fs::create_dir(&dir)
            && e.kind() != std::io::ErrorKind::AlreadyExists
        {
            return Err(message(e));
        }
    }
    if !dir.symlink_metadata().map_err(message)?.is_dir()
        || dir.canonicalize().map_err(message)? != dir
    {
        return Err("不允许符号链接或非目录路径".into());
    }
    Ok(dir)
}

async fn serve(args: cli::Options) -> anyhow::Result<()> {
    use axum_server::tls_rustls::RustlsConfig;
    let tls =
        RustlsConfig::from_pem_file(args.config.join("cert.pem"), args.config.join("key.pem"))
            .await?;
    let token = fs::read_to_string(args.config.join("token"))?
        .trim()
        .to_owned();
    ensure!(
        token.len() >= 32 && token.is_ascii(),
        "invalid management token"
    );
    let root = args.root.canonicalize()?;
    let state = args.data.canonicalize()?;
    ensure!(
        !state.starts_with(&root) && !root.starts_with(&state),
        "overlapping storage"
    );
    let lock = fs::File::create(state.join("service.lock"))?;
    lock.try_lock()
        .context("another daemon owns this state directory")?;
    let settings_path = state.join("service.json");
    let mut prefs: Preferences = match fs::File::open(&settings_path) {
        Ok(file) => serde_json::from_reader(file)?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Preferences {
            name: "Debian RustSync".into(),
            bind: args.bind,
            ..Default::default()
        },
        Err(e) => return Err(e.into()),
    };
    prefs.retain_repositories();
    ensure!(
        prefs.bind.ip() == args.bind.ip(),
        "invalid configured bind address"
    );
    let device = Receiver::open_device(&state)?;
    device.set_direct_hosts(&prefs.hosts)?;
    device.configure_relay(prefs.relay, prefs.relay_kib);
    device.set_device_name(prefs.name.clone());
    let peer = device.start_peer(prefs.bind).await?;
    let desktop = Desktop {
        root,
        settings_path,
        preferences: Mutex::new(prefs.clone()),
        listener: async_runtime::Mutex::new(Some(peer)),
        repositories: Default::default(),
        folder_changes: Default::default(),
        startup: tokio::sync::watch::channel(None).0,
    };
    restore(&desktop, &device, prefs).await;
    let server = Arc::new(Server {
        desktop,
        device,
        cache: Default::default(),
        token,
        bind_ip: args.bind.ip(),
    });
    if let Ok(meta) = args.socket.symlink_metadata() {
        ensure!(meta.file_type().is_socket(), "not a socket");
        ensure!(
            tokio::net::UnixStream::connect(&args.socket).await.is_err(),
            "socket in use"
        );
        fs::remove_file(&args.socket)?;
    }
    let socket = UnixListener::bind(&args.socket)?;
    fs::set_permissions(&args.socket, fs::Permissions::from_mode(0o600))?;
    let (private, web) = api::routers(server.clone());
    let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    let shutdown = axum_server::Handle::new();
    let web = axum_server::bind_rustls(args.web, tls)
        .handle(shutdown.clone())
        .serve(web.into_make_service());
    let (stop, stopped) = tokio::sync::oneshot::channel();
    let local = axum::serve(socket, private).with_graceful_shutdown(async {
        let _ = stopped.await;
    });
    let local = std::future::IntoFuture::into_future(local);
    tokio::pin!(local, web);
    eprintln!("RustSync HTTPS {} / peer {}", args.web, args.bind);
    tokio::select! {
        r=&mut web=>return Ok(r?),
        r=&mut local=>return Ok(r?),
        _=terminate.recv()=>{},
        _=tokio::signal::ctrl_c()=>{},
        _=schedule(&server.desktop, &server.device)=>anyhow::bail!("scheduler stopped"),
    }
    let _ = stop.send(());
    shutdown.graceful_shutdown(Some(Duration::from_secs(5)));
    let _ = tokio::time::timeout(Duration::from_secs(6), async { tokio::join!(local, web) }).await;
    if let Some(node) = server.desktop.listener.lock().await.take() {
        node.stop().await?;
    }
    fs::remove_file(args.socket)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn confines_repository_roots() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path();
        fs::create_dir(root.join("资料")).unwrap();
        std::os::unix::fs::symlink("/", root.join("link")).unwrap();
        assert_eq!(
            server_directory(root, Path::new("资料"), false).unwrap(),
            root.join("资料")
        );
        for name in [
            "",
            "..",
            "../etc",
            "a/b",
            "/etc",
            ".RustSync",
            "link",
            "missing",
        ] {
            assert!(server_directory(root, Path::new(name), false).is_err());
        }
    }
}
