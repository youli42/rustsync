use std::fs;

use rustsync::Receiver;
use tempfile::tempdir;

#[test]
fn identity_is_persisted_outside_the_database() {
    let root = tempdir().unwrap();
    let state = root.path().join("state");
    let receiver = Receiver::open(&state).unwrap();
    let id = receiver.device_id().unwrap();
    let key = state.join("identity.key");
    assert_eq!(fs::read(&key).unwrap().len(), 32);

    // 身份不依赖数据库：删掉 SQLite 后仍然是同一台设备。
    fs::remove_file(state.join("index.sqlite3")).unwrap();
    let reopened = Receiver::open(&state).unwrap();
    assert_eq!(reopened.device_id().unwrap(), id);
}

#[test]
fn legacy_database_identity_is_migrated() {
    let root = tempdir().unwrap();
    let state = root.path().join("state");
    fs::create_dir_all(&state).unwrap();
    let key = [7u8; 32];
    let db = rusqlite::Connection::open(state.join("index.sqlite3")).unwrap();
    db.execute_batch("CREATE TABLE device (singleton INTEGER PRIMARY KEY, key BLOB NOT NULL);")
        .unwrap();
    db.execute("INSERT INTO device VALUES (1, ?1)", [key.as_slice()])
        .unwrap();
    drop(db);

    let receiver = Receiver::open(&state).unwrap();
    let id = receiver.device_id().unwrap();
    assert_eq!(fs::read(state.join("identity.key")).unwrap(), key);
    assert_eq!(id, iroh::SecretKey::from_bytes(&key).public().to_string());

    let db = rusqlite::Connection::open(state.join("index.sqlite3")).unwrap();
    let count: i64 = db
        .query_row("SELECT COUNT(*) FROM device", [], |row| row.get(0))
        .unwrap();
    assert_eq!(count, 0, "迁移后数据库不应再保存密钥");
    drop(db);
    let raw = fs::read(state.join("index.sqlite3")).unwrap();
    assert!(
        !raw.windows(32).any(|window| window == &key[..]),
        "旧密钥字节不应残留在数据库文件里"
    );
}

#[cfg(unix)]
#[test]
fn identity_file_is_private_on_unix() {
    use std::os::unix::fs::PermissionsExt;

    let root = tempdir().unwrap();
    let state = root.path().join("state");
    Receiver::open(&state).unwrap().device_id().unwrap();
    let mode = fs::metadata(state.join("identity.key"))
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o600);
}

#[test]
fn legacy_identity_row_is_wiped_even_when_the_file_already_exists() {
    let root = tempdir().unwrap();
    let state = root.path().join("state");
    let receiver = Receiver::open(&state).unwrap();
    let id = receiver.device_id().unwrap();

    // 模拟上次迁移在写文件后、删行前中断。
    let key = [9u8; 32];
    let db = rusqlite::Connection::open(state.join("index.sqlite3")).unwrap();
    db.execute("INSERT INTO device VALUES (1, ?1)", [key.as_slice()])
        .unwrap();
    drop(db);

    let reopened = Receiver::open(&state).unwrap();
    assert_eq!(reopened.device_id().unwrap(), id, "文件里的身份优先");
    let db = rusqlite::Connection::open(state.join("index.sqlite3")).unwrap();
    let count: i64 = db
        .query_row("SELECT COUNT(*) FROM device", [], |row| row.get(0))
        .unwrap();
    assert_eq!(count, 0);
    drop(db);
    let raw = fs::read(state.join("index.sqlite3")).unwrap();
    assert!(
        !raw.windows(32).any(|window| window == &key[..]),
        "旧密钥字节不应残留在数据库文件里"
    );
}

#[test]
fn concurrent_first_open_shares_one_identity() {
    let root = tempdir().unwrap();
    let state = root.path().join("state");
    let first = state.clone();
    let a = std::thread::spawn(move || Receiver::open(&first).unwrap().device_id().unwrap());
    let second = state.clone();
    let b = std::thread::spawn(move || Receiver::open(&second).unwrap().device_id().unwrap());
    assert_eq!(a.join().unwrap(), b.join().unwrap());
}
