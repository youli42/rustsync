#![cfg(all(feature = "sftp", any(windows, target_os = "linux")))]
use anyhow::Result;
use russh::keys::{Algorithm, PrivateKey, ssh_key::LineEnding};
use rustsync::{
    FolderReplica, Receiver,
    services::{Host, Services},
};
use serde_json::json;
use std::{fs, process::Command, sync::Arc};
use tokio::sync::Mutex;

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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn openssh_enforces_directory_access_and_opt_in_writes() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    let device = Receiver::open_device(&root.join("device"))?;
    let dir = root.join("repo");
    fs::create_dir_all(dir.join("team/docs"))?;
    fs::write(dir.join("private"), b"outside")?;
    let bytes = vec![42; 190_000];
    fs::write(dir.join("team/docs/file.bin"), &bytes)?;
    let folder = FolderReplica::open(&device, &dir)?;
    folder.initialize_files()?;
    folder.create_repository().await?;
    let repo = Arc::new(Repo(folder, Mutex::new(())));
    let mut services = Services::default();
    let id = "org.rustsync.sftp";
    assert!(!services.running(id));
    let addr = std::net::TcpListener::bind("127.0.0.1:0")?.local_addr()?;
    let key = PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519)?;
    #[cfg(windows)]
    {
        // Only the test account should be able to read the ephemeral client key.
        let user = std::env::var("USERNAME")?;
        let acl = Command::new("icacls")
            .arg(root)
            .args(["/inheritance:r", "/grant:r", &format!("{user}:(OI)(CI)F")])
            .output()?;
        assert!(
            acl.status.success(),
            "{}",
            String::from_utf8_lossy(&acl.stderr)
        );
    }
    key.write_openssh_file(root.join("client"), LineEnding::LF)?;
    let mut config = json!(null);
    let status = services.command(
        &repo,
        id,
        None,
        json!({"action":"enable","bind":addr,"root":"team",
        "client":key.public_key().to_openssh()?}),
        |c| {
            config = c;
            Ok(())
        },
    )?;
    assert_eq!(status["running"], true);
    assert!(status.get("host_key").is_none());
    let server = PrivateKey::from_openssh(config["host_key"].as_str().unwrap())?;
    fs::write(
        root.join("known_hosts"),
        format!(
            "[127.0.0.1]:{} {}\n",
            addr.port(),
            server.public_key().to_openssh()?
        ),
    )?;
    let run = |batch: &str| -> Result<std::process::Output> {
        fs::write(root.join("batch"), batch)?;
        Ok(Command::new("sftp")
            .current_dir(root)
            .args([
                "-F",
                "none",
                "-o",
                "IdentitiesOnly=yes",
                "-o",
                "IdentityAgent=none",
                "-o",
                "StrictHostKeyChecking=yes",
                "-o",
                "UserKnownHostsFile=known_hosts",
                "-o",
                "ConnectTimeout=5",
                "-i",
                "client",
                "-b",
                "batch",
                "-P",
            ])
            .arg(addr.port().to_string())
            .arg("rustsync@127.0.0.1")
            .output()?)
    };
    let result = run("ls -l\nget docs/file.bin copy\n")?;
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    assert_eq!(fs::read(root.join("copy"))?, bytes);
    assert!(!run("get ../private leaked\n")?.status.success());
    assert!(!root.join("leaked").exists());
    assert!(!run("put copy docs/new\n")?.status.success());
    assert!(!dir.join("team/docs/new").exists());
    services.command(
        &repo,
        id,
        Some(&config),
        json!({"action":"disable"}),
        |_| Ok(()),
    )?;
    assert!(!services.running(id));
    assert_eq!(config["writable"], false);
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    let change = json!({"action":"enable","bind":addr,"root":"team",
        "writable":true,"client":key.public_key().to_openssh()?});
    services.command(&repo, id, Some(&config), change, |_| Ok(()))?;
    fs::write(root.join("short"), b"new")?;
    fs::write(root.join("empty"), b"")?;
    let upload = run(
        "mkdir uploads\nput copy uploads/new\nget uploads/new verify\nput short uploads/new\nput empty uploads/empty\n",
    )?;
    assert!(
        upload.status.success(),
        "{} {}",
        String::from_utf8_lossy(&upload.stdout),
        String::from_utf8_lossy(&upload.stderr)
    );
    assert_eq!(fs::read(root.join("verify"))?, bytes);
    assert_eq!(fs::read(dir.join("team/uploads/new"))?, b"new");
    assert_eq!(fs::metadata(dir.join("team/uploads/empty"))?.len(), 0);
    assert!(!run("put short ../private\n")?.status.success());
    assert_eq!(fs::read(dir.join("private"))?, b"outside");
    fs::write(dir.join("team/uploads/new"), b"local change")?;
    assert!(!run("put copy uploads/new\n")?.status.success());
    assert_eq!(fs::read(dir.join("team/uploads/new"))?, b"local change");
    Ok(())
}
