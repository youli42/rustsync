//! The CLI connects over a private Unix socket. The HTTPS listener exposes the
//! same router after bearer authentication. Only the daemon owns the peer.
mod api;
mod cli;
mod portable;
mod storage;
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
    portable: Option<portable::Login>,
    bind_ip: std::net::IpAddr,
}

fn free_bytes(root: &Path) -> Result<u64, String> {
    let v = rustix::fs::statvfs(root).map_err(message)?;
    Ok(v.f_bavail.saturating_mul(v.f_frsize))
}
async fn serve(args: cli::Options, portable: Option<portable::Login>) -> anyhow::Result<()> {
    use axum_server::tls_rustls::RustlsConfig;
    let tls =
        RustlsConfig::from_pem_file(args.config.join("cert.pem"), args.config.join("key.pem"))
            .await?;
    let token = if portable.is_some() {
        portable::secret()?
    } else {
        fs::read_to_string(args.config.join("token"))?
            .trim()
            .to_owned()
    };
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
    storage::init(&prefs);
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
        portable,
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
        .serve(web.into_make_service_with_connect_info::<std::net::SocketAddr>());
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
