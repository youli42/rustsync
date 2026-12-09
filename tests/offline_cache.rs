use std::{
    fs,
    io::{BufRead, BufReader},
    path::Path,
    process::{Child, Command, Stdio},
    sync::mpsc,
    thread,
    time::Duration,
};

use image::{Rgb, RgbImage};
use rustsync::Receiver;
use tempfile::tempdir;

fn cli(state: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_rustsync"));
    command.arg("--state").arg(state);
    command
}

fn run(state: &Path, args: &[&str]) -> String {
    let output = cli(state).args(args).output().unwrap();
    assert!(
        output.status.success(),
        "{args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

struct Publisher(Child);

impl Publisher {
    fn start(state: &Path, shared: &Path, allowed: &str) -> (Self, String) {
        let child = cli(state)
            .arg("share")
            .arg(shared)
            .args(["--allow", allowed])
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut publisher = Self(child);
        let stdout = publisher.0.stdout.take().unwrap();
        let (send, receive) = mpsc::channel();
        thread::spawn(move || {
            let mut pairing = String::new();
            BufReader::new(stdout).read_line(&mut pairing).unwrap();
            let _ = send.send(pairing);
        });
        let pairing = receive.recv_timeout(Duration::from_secs(20)).unwrap();
        assert!(
            !pairing.trim().is_empty(),
            "publisher printed no pairing address"
        );
        (publisher, pairing.trim().to_owned())
    }
}

impl Drop for Publisher {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[tokio::test]
async fn receiver_api_previews_and_releases_files_offline() {
    let root = tempdir().unwrap();
    let sender = root.path().join("sender");
    let receiver = root.path().join("receiver");
    let shared = root.path().join("shared");
    fs::create_dir(&shared).unwrap();
    let source = shared.join("photo.png");
    RgbImage::from_pixel(640, 320, Rgb([10, 25, 44]))
        .save(&source)
        .unwrap();
    fs::copy(&source, shared.join("alias.png")).unwrap();
    fs::write(shared.join("invalid.png"), b"not an image").unwrap();

    let api = Receiver::open(&receiver).unwrap();
    assert!(api.index().unwrap().is_none());
    let id = api.device_id().unwrap();
    assert_eq!(run(&receiver, &["id"]).trim(), id);
    let (publisher, peer) = Publisher::start(&sender, &shared, &id);
    assert_eq!(api.sync(&peer).await.unwrap(), 3);
    let snapshot = api.index().unwrap().unwrap();
    assert_eq!(snapshot.peer, peer);
    assert_eq!(snapshot.files.len(), 3);
    assert!(snapshot.files.iter().all(|file| !file.local));
    assert_eq!(
        snapshot
            .files
            .iter()
            .filter(|file| file.has_preview)
            .count(),
        2
    );
    assert!(!receiver.join("cache").exists());
    let preview = api.preview("photo.png").unwrap();
    let thumbnail = image::load_from_memory(&preview.jpeg).unwrap();
    assert_eq!((thumbnail.width(), thumbnail.height()), (256, 128));
    assert_eq!(api.preview("alias.png").unwrap().path, preview.path);
    assert!(api.preview("invalid.png").is_err());
    let cache = api.get("photo.png").await.unwrap();
    let original = fs::read(&source).unwrap();
    assert_eq!(fs::read(&cache).unwrap(), original);
    drop(publisher);

    assert_eq!(api.release("photo.png").unwrap(), 0);
    let offline = api.index().unwrap().unwrap();
    let local_paths: Vec<_> = offline
        .files
        .iter()
        .filter(|file| file.local)
        .map(|file| file.path.as_str())
        .collect();
    assert_eq!(local_paths, ["alias.png"]);
    assert!(cache.is_file());
    assert_eq!(api.release("alias.png").unwrap(), original.len() as u64);
    assert!(!cache.exists());
    assert_eq!(api.preview("photo.png").unwrap().jpeg, preview.jpeg);
    assert!(api.sync("invalid address").await.is_err());
    assert_eq!(api.index().unwrap().unwrap().peer, peer);
    assert_eq!(fs::read(source).unwrap(), original);
}

#[test]
fn old_index_and_cached_files_remain_usable() {
    let state = tempdir().unwrap();
    let cache = state.path().join("cache");
    fs::create_dir(&cache).unwrap();
    let body = b"preexisting cache";
    let hash = blake3::hash(body).to_hex().to_string();
    let cached = cache.join(&hash);
    fs::write(&cached, body).unwrap();
    let db = rusqlite::Connection::open(state.path().join("index.sqlite3")).unwrap();
    db.execute_batch(
        "CREATE TABLE source (singleton INTEGER PRIMARY KEY, peer TEXT NOT NULL);
         CREATE TABLE files (path TEXT PRIMARY KEY NOT NULL, size INTEGER NOT NULL, hash TEXT NOT NULL);",
    ).unwrap();
    let peer = format!("{}@127.0.0.1:1", iroh::SecretKey::generate().public());
    db.execute("INSERT INTO source VALUES (1, ?1)", [peer])
        .unwrap();
    db.execute(
        "INSERT INTO files VALUES ('old.txt', ?1, ?2)",
        rusqlite::params![body.len() as i64, hash],
    )
    .unwrap();
    drop(db);

    let list = run(state.path(), &["list"]);
    assert!(list.contains(&format!("local\t{}\told.txt", body.len())));
    let result = run(state.path(), &["get", "old.txt"]);
    assert_eq!(fs::read(result.trim()).unwrap(), body);
    run(state.path(), &["release", "old.txt"]);
    assert!(!cached.exists());
}
