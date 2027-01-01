#![cfg(all(feature = "webdav", any(windows, target_os = "linux")))]
use anyhow::Result;
use base64::{Engine, engine::general_purpose::STANDARD};
use rustls::{
    ClientConfig, RootCertStore,
    pki_types::{CertificateDer, pem::PemObject},
};
use rustsync::{FolderReplica, Receiver, StorageKind, blocks, webdav::*};
use serde_json::json;
use std::{fs, net::SocketAddr, sync::Arc};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
    sync::Mutex,
};
use tokio_rustls::{TlsConnector, client::TlsStream};

struct Repo(FolderReplica, Mutex<()>);
impl Host for Repo {
    fn folder(&self) -> &FolderReplica {
        &self.0
    }
    fn sync_lock(&self) -> &Mutex<()> {
        &self.1
    }
    fn available(&self) -> bool {
        true
    }
}
struct Fixture {
    repo: Arc<Repo>,
    config: Config,
    server: Option<Server>,
    addr: SocketAddr,
    key: String,
    admin: String,
    device: Receiver,
    _tmp: tempfile::TempDir,
}
impl Fixture {
    fn change(&mut self, change: Change) -> Result<serde_json::Value> {
        let status = self
            .config
            .clone()
            .configure(&self.repo, &mut self.server, change, |c| {
                self.config = c;
                Ok(())
            })?;
        let result = serde_json::to_value(status)?;
        assert!(result.get("key").is_none() && !result.to_string().contains("digest"));
        Ok(result)
    }
    fn grant(&mut self, name: &str, role: Role, root: &str) -> Result<String> {
        let result = self.change(Change::Grant {
            name: name.into(),
            role,
            root: root.into(),
        })?;
        let pass = result["password"].as_str().unwrap();
        assert!(!serde_json::to_string(&self.config)?.contains(pass));
        Ok(STANDARD.encode(format!("{name}:{pass}")))
    }
    async fn setup(kind: StorageKind) -> Result<Self> {
        let tmp = tempfile::tempdir()?;
        let device = Receiver::open_device(&tmp.path().join("device"))?;
        let dir = tmp.path().join("repo");
        fs::create_dir_all(dir.join("team"))?;
        fs::write(dir.join("team/doc.txt"), "first")?;
        fs::write(dir.join("private"), "outside")?;
        let folder = FolderReplica::open(&device, &dir)?;
        folder.initialize_files()?;
        let key = Box::pin(folder.create_repository()).await?;
        if kind == StorageKind::Blocks {
            folder.rebuild_storage(kind)?;
        }
        let addr = std::net::TcpListener::bind("127.0.0.1:0")?.local_addr()?;
        let mut f = Self {
            repo: Arc::new(Repo(folder, Mutex::new(()))),
            config: Config::default(),
            server: None,
            addr,
            key,
            admin: String::new(),
            device,
            _tmp: tmp,
        };
        f.admin = f.grant("admin", Role::Manage, "")?;
        f.change(Change::Enable { bind: addr })?;
        Ok(f)
    }
    async fn connect(&self) -> Result<TlsStream<TcpStream>> {
        let status = serde_json::to_value(self.config.clone().configure(
            &self.repo,
            &mut None,
            Change::Status,
            |_| unreachable!(),
        )?)?;
        let mut roots = RootCertStore::empty();
        roots.add(CertificateDer::from_pem_slice(
            status["certificate"].as_str().unwrap().as_bytes(),
        )?)?;
        let tls = ClientConfig::builder()
            .with_root_certificates(roots)
            .with_no_client_auth();
        Ok(TlsConnector::from(Arc::new(tls))
            .connect(self.addr.ip().into(), TcpStream::connect(self.addr).await?)
            .await?)
    }
    async fn request(
        &self,
        auth: &str,
        line: &str,
        headers: &str,
        body: &str,
        status: u16,
    ) -> Result<String> {
        let mut stream = self.connect().await?;
        let request = format!(
            "{line} HTTP/1.1\r\nHost: {}\r\nAuthorization: Basic {auth}\r\nConnection: close\r\n{headers}Content-Length: {}\r\n\r\n{body}",
            self.addr,
            body.len()
        );
        stream.write_all(request.as_bytes()).await?;
        // TLS may buffer the tail of a large PUT even after write_all succeeds.
        stream.flush().await?;
        let mut out = Vec::new();
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            stream.read_to_end(&mut out),
        )
        .await?;
        if let Err(e) = result
            && e.kind() != std::io::ErrorKind::UnexpectedEof
        {
            return Err(e.into());
        }
        let text = String::from_utf8(out)?;
        assert!(
            text.starts_with(&format!("HTTP/1.1 {status} ")),
            "{line} expected {status}, got {text}"
        );
        Ok(text)
    }
    async fn send(&self, line: &str, headers: &str, body: &str, status: u16) -> Result<String> {
        self.request(&self.admin, line, headers, body, status).await
    }
    fn history(&self, path: &str, expected: &[&str]) -> Result<()> {
        let versions = blocks::file_history_page(&self.repo.0.directory, path, None)?.versions;
        assert_eq!(
            versions.iter().map(|v| v.hash.clone()).collect::<Vec<_>>(),
            expected
                .iter()
                .map(|s| blake3::hash(s.as_bytes()).to_string())
                .collect::<Vec<_>>()
        );
        Ok(())
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn layouts_edits_moves_ranges_and_history() -> Result<()> {
    for kind in [StorageKind::Files, StorageKind::Blocks] {
        let f = Fixture::setup(kind).await?;
        let listing = f.send("PROPFIND /", "Depth: 1\r\n", "", 207).await?;
        assert!(listing.contains("team") && !listing.contains(".RustSync"));
        let head = f.send("HEAD /team/doc.txt", "", "", 200).await?;
        let tag = head
            .lines()
            .find_map(|line| line.strip_prefix("etag: "))
            .unwrap();
        assert!(
            f.send("GET /team/doc.txt", "Range: bytes=1-3\r\n", "", 206)
                .await?
                .contains("irs")
        );
        f.send(
            "PUT /team/doc.txt",
            &format!("If-Match: {tag}\r\n"),
            "second",
            204,
        )
        .await?;
        f.send(
            "PUT /team/doc.txt",
            &format!("If-Match: {tag}\r\n"),
            "stale",
            412,
        )
        .await?;
        f.send("PUT /team/doc.txt", "If-None-Match: *\r\n", "bad", 412)
            .await?;
        f.send("MKCOL /next/", "", "", 201).await?;
        f.send("MOVE /team/doc.txt", "Destination: /private\r\n", "", 412)
            .await?;
        f.send(
            "MOVE /team/doc.txt",
            &format!("Destination: https://{}/next/new.txt\r\n", f.addr),
            "",
            201,
        )
        .await?;
        f.send("MOVE /next/", "Destination: /renamed/\r\n", "", 201)
            .await?;
        f.send("PUT /renamed/new.txt", "", "third", 204).await?;
        Box::pin(f.repo.0.sync(&f.key, true, false)).await?;
        f.history("renamed/new.txt", &["second", "first"])?;
        assert!(
            f.send("GET /renamed/new.txt", "", "", 200)
                .await?
                .contains("third")
        );
        assert_eq!(
            f.repo.0.directory.join("renamed/new.txt").is_file(),
            kind == StorageKind::Files
        );
        f.send("PUT /renamed/%E6%96%87%E4%BB%B6", "", "upload", 201)
            .await?;
        f.send("DELETE /renamed/", "", "", 204).await?;
        Box::pin(f.repo.0.sync(&f.key, true, false)).await?;
        f.send("GET /renamed/new.txt", "", "", 404).await?;
        f.send("GET /private", "", "", 200).await?;
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn scoped_access_revocation_and_disk_conflicts() -> Result<()> {
    let mut f = Fixture::setup(StorageKind::Files).await?;
    let read = f.grant("reader", Role::Read, "team")?;
    let write = f.grant("editor", Role::Write, "team")?;
    f.request("bad", "GET /", "", "", 401).await?;
    let list = f
        .request(&read, "PROPFIND /", "Depth: 1\r\n", "", 207)
        .await?;
    let xml = list.split_once("\r\n\r\n").unwrap().1;
    assert!(
        xml.contains("doc.txt") && !xml.contains("private") && !xml.contains("team/"),
        "{xml}"
    );
    for path in [
        "%2e%2e/private",
        "%2erustSync/index.sqlite3",
        "b%5cfile",
        "a%2Fb",
        "nul.txt",
        "C%3a",
    ] {
        f.request(&write, &format!("PUT /{path}"), "", "bad", 403)
            .await?;
    }
    f.request(&read, "GET /private", "", "", 404).await?;
    for method in ["DELETE", "MOVE", "PUT", "MKCOL"] {
        f.request(&read, &format!("{method} /doc.txt"), "", "", 403)
            .await?;
    }
    f.request(&write, "DELETE /doc.txt", "", "", 403).await?;
    f.request(
        &write,
        "MOVE /doc.txt",
        "Destination: https://foreign.invalid/file\r\n",
        "",
        502,
    )
    .await?;
    f.send("DELETE /", "", "", 403).await?;
    f.request(&write, "PUT /added", "", "ok", 201).await?;
    f.send("GET /team/added", "", "", 200).await?;
    let mut stream = f.connect().await?;
    stream.write_all(format!("PUT /doc.txt HTTP/1.1\r\nHost: {}\r\nAuthorization: Basic {write}\r\nContent-Length: 8\r\nExpect: 100-continue\r\nConnection: close\r\n\r\n",f.addr).as_bytes()).await?;
    stream.flush().await?;
    let mut buf = [0; 25];
    stream.read_exact(&mut buf).await?;
    assert_eq!(&buf, b"HTTP/1.1 100 Continue\r\n\r\n");
    f.change(Change::Revoke {
        name: "editor".into(),
    })?;
    stream.write_all(b"revoked!").await?;
    stream.flush().await?;
    stream.read_exact(&mut buf).await?;
    assert!(buf.starts_with(b"HTTP/1.1 403"));
    f.request(&write, "GET /doc.txt", "", "", 401).await?;
    let file = f.repo.0.directory.join("team/doc.txt");
    assert_eq!(fs::read(&file)?, b"first");
    fs::write(&file, "unsynced")?;
    f.send("PUT /team/doc.txt", "", "lost", 409).await?;
    f.send("DELETE /team/", "", "", 409).await?;
    assert_eq!(fs::read(&file)?, b"unsynced");
    let status = f.change(Change::Status)?;
    assert_eq!(status["running"], json!(true));
    assert!(status["password"].is_null());
    f.change(Change::Disable)?;
    assert!(f.server.is_none());
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn webdav_and_peer_edits_share_one_lineage() -> Result<()> {
    let f = Fixture::setup(StorageKind::Blocks).await?;
    let dir = f._tmp.path().join("other");
    fs::create_dir_all(&dir)?;
    let device = Receiver::open_device(&f._tmp.path().join("device-b"))?;
    let b = FolderReplica::open(&device, &dir)?;
    b.initialize_files()?;
    let a = &f.repo.0;
    let addr = "127.0.0.1:0".parse()?;
    let _an = f.device.start_peer(addr).await?;
    let _bn = device.start_peer(addr).await?;
    let _sa = a.serve();
    let invite = a.share_code(rustsync::ShareCodeKind::Permanent).await?;
    Box::pin(b.sync(&invite, true, false)).await?;
    let _sb = b.serve();
    assert_eq!(fs::read(dir.join("team/doc.txt"))?, b"first");
    f.send("PUT /team/doc.txt", "", "second", 204).await?;
    Box::pin(b.sync(&f.key, true, false)).await?;
    assert_eq!(fs::read(dir.join("team/doc.txt"))?, b"second");
    f.send("MOVE /team/", "Destination: /moved/\r\n", "", 201)
        .await?;
    f.send("PUT /moved/doc.txt", "", "third", 204).await?;
    Box::pin(b.sync(&f.key, true, false)).await?;
    assert!(!dir.join("team").exists());
    assert_eq!(fs::read(dir.join("moved/doc.txt"))?, b"third");
    fs::write(dir.join("moved/doc.txt"), "fourth")?;
    Box::pin(b.sync(&f.key, true, false)).await?;
    Box::pin(a.sync(&f.key, true, false)).await?;
    assert!(
        f.send("GET /moved/doc.txt", "", "", 200)
            .await?
            .contains("fourth")
    );
    f.history("moved/doc.txt", &["third", "second", "first"])?;
    let versions = blocks::file_history_page(&dir, "moved/doc.txt", None)?.versions;
    assert_eq!(versions.len(), 3);
    f.send("DELETE /moved/", "", "", 204).await?;
    Box::pin(b.sync(&f.key, true, false)).await?;
    assert!(!dir.join("moved").exists());
    assert_eq!(fs::read(dir.join("private"))?, b"outside");
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn failed_save_restart_and_stale_upload() -> Result<()> {
    let mut f = Fixture::setup(StorageKind::Files).await?;
    let failed = f.config.clone().configure(
        &f.repo,
        &mut f.server,
        Change::Revoke {
            name: "admin".into(),
        },
        |_| Err("failed".into()),
    );
    assert!(failed.is_err());
    f.send("GET /team/doc.txt", "", "", 200).await?;
    let config: Config = serde_json::from_slice(&serde_json::to_vec(&f.config)?)?;
    let old = f.server.take().unwrap();
    drop(old);
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    f.server = config.restore(&f.repo)?;
    f.send("GET /team/doc.txt", "", "", 200).await?;
    let mut stream = f.connect().await?;
    stream.write_all(format!("PUT /team/doc.txt HTTP/1.1\r\nHost: {}\r\nAuthorization: Basic {}\r\nContent-Length: 5\r\nExpect: 100-continue\r\nConnection: close\r\n\r\n",f.addr,f.admin).as_bytes()).await?;
    stream.flush().await?;
    let mut buf = [0; 25];
    stream.read_exact(&mut buf).await?;
    assert_eq!(&buf, b"HTTP/1.1 100 Continue\r\n\r\n");
    f.send("DELETE /team/doc.txt", "", "", 204).await?;
    f.send("PUT /team/doc.txt", "", "first", 201).await?;
    stream.write_all(b"stale").await?;
    stream.flush().await?;
    stream.read_exact(&mut buf).await?;
    assert!(buf.starts_with(b"HTTP/1.1 409"));
    assert_eq!(fs::read(f.repo.0.directory.join("team/doc.txt"))?, b"first");
    f.history("team/doc.txt", &[])?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn packed_ranges_and_interrupted_upload() -> Result<()> {
    let f = Fixture::setup(StorageKind::Blocks).await?;
    let data = format!(
        "{}cross-boundary{}",
        "x".repeat(65532),
        "y".repeat(128 * 1024)
    );
    f.send("PUT /big.bin", "", &data, 201).await?;
    let res = f
        .send("GET /big.bin", "Range: bytes=65532-65545\r\n", "", 206)
        .await?;
    assert!(res.ends_with("cross-boundary"));
    f.send("GET /big.bin", "Range: bytes=999999-\r\n", "", 416)
        .await?;
    let mut stream = f.connect().await?;
    stream.write_all(format!("PUT /big.bin HTTP/1.1\r\nHost: {}\r\nAuthorization: Basic {}\r\nContent-Length: 20\r\nConnection: close\r\n\r\nshort",f.addr,f.admin).as_bytes()).await?;
    stream.flush().await?;
    stream.shutdown().await?;
    let mut ignored = Vec::new();
    let _ = stream.read_to_end(&mut ignored).await;
    assert!(f.send("GET /big.bin", "", "", 200).await?.ends_with(&data));
    f.history("big.bin", &[])?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn service_registry_dispatch_stop_and_restore() -> Result<()> {
    use rustsync::services::{Services, Settings};
    let mut f = Fixture::setup(StorageKind::Files).await?;
    f.change(Change::Disable)?;
    let mut plugins = Services::<Repo>::default();
    let catalog = plugins.catalog();
    assert_eq!(
        catalog
            .iter()
            .filter(|item| item.id == ID && item.api_version == 1)
            .count(),
        1
    );
    let status = json!({"action": "status"});
    assert!(
        plugins
            .command(&f.repo, "missing", None, status.clone(), |_| unreachable!())
            .is_err()
    );
    let mut settings = Settings::from([(ID.into(), json!({"broken":true}))]);
    assert_eq!(plugins.restore(&f.repo, Some(&settings)).len(), 1);
    let config = serde_json::to_value(&f.config)?;
    let grant = json!({"action":"grant", "name":"new", "role":"read", "root":""});
    assert!(
        plugins
            .command(&f.repo, ID, Some(&config), grant, |_| Err(
                "disk full".into()
            ))
            .is_err()
    );
    f.addr = std::net::TcpListener::bind("127.0.0.1:0")?.local_addr()?;
    let enabled = plugins.command(
        &f.repo,
        ID,
        Some(&config),
        json!({"action":"enable","bind":f.addr}),
        |next| {
            settings.insert(ID.into(), next);
            Ok(())
        },
    )?;
    assert_eq!(enabled["running"], true);
    assert_eq!(enabled["users"].as_array().unwrap().len(), 1);
    assert!(enabled.get("key").is_none() && !enabled.to_string().contains("digest"));
    f.config = serde_json::from_value(settings[ID].clone())?;
    f.send("PUT /plugin.txt", "", "plugin", 201).await?;
    assert!(plugins.running(ID));
    assert!(plugins.configured(ID, &settings[ID]));
    plugins.switch(&f.repo, ID, false, settings.get(ID))?;
    assert!(!plugins.running(ID));
    let stopped = plugins.command(&f.repo, ID, settings.get(ID), status, |_| unreachable!())?;
    assert_eq!(stopped["running"], false);
    assert_eq!(stopped["enabled"], true);
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        while TcpStream::connect(f.addr).await.is_ok() {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await?;
    plugins.switch(&f.repo, ID, true, settings.get(ID))?;
    assert!(plugins.running(ID));
    assert!(
        f.send("GET /plugin.txt", "", "", 200)
            .await?
            .contains("plugin")
    );
    Ok(())
}
