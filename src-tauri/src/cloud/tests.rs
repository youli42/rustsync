use super::*;
use rustsync::{FolderReplica, Receiver};

#[test]
#[ignore = "temporarily registers an isolated working directory with Windows"]
fn pending_join_retries_and_syncs_when_another_member_returns() {
    use crate::{Preferences, folder_list, poll_joins, queue_join, remove_share, restore};
    use rustsync::{ShareCodeKind, SyncMode};
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let work = root.join("work");
    let source = root.join("source");
    fs::create_dir(&work).unwrap();
    fs::create_dir(&source).unwrap();
    fs::write(source.join("hello.txt"), "hello").unwrap();
    let _apt = Apartment::enter().unwrap();
    tauri::async_runtime::block_on(async {
        let server = Receiver::open_device(&root.join("server")).unwrap();
        let _node = server
            .start_peer("127.0.0.1:0".parse().unwrap())
            .await
            .unwrap();
        let origin = FolderReplica::open(&server, &source).unwrap();
        origin.create_repository().await.unwrap();
        let share = origin.serve();
        let code = origin.share_code(ShareCodeKind::Permanent).await.unwrap();
        let bootstrap = origin.share_code(ShareCodeKind::Temporary).await.unwrap();
        let alternate = Receiver::open_device(&root.join("alternate")).unwrap();
        let _listener = alternate
            .start_peer("127.0.0.1:0".parse().unwrap())
            .await
            .unwrap();
        let mirror = root.join("mirror");
        fs::create_dir(&mirror).unwrap();
        let member = FolderReplica::open(&alternate, &mirror).unwrap();
        member.sync(&bootstrap, true, false).await.unwrap();
        drop(share);
        let state = root.join("state");
        let client = Receiver::open_device(&state).unwrap();
        let _client_node = client
            .start_peer("127.0.0.1:0".parse().unwrap())
            .await
            .unwrap();
        let settings_path = state.join("desktop.json");
        let open = |prefs| Desktop {
            settings_path: settings_path.clone(),
            preferences: Mutex::new(prefs),
            listener: Default::default(),
            repositories: Default::default(),
            folder_changes: Default::default(),
            startup: tokio::sync::watch::channel(None).0,
        };
        let desktop = open(Preferences::default());
        let id = queue_join(
            &desktop,
            &client,
            code.clone(),
            work.clone(),
            SyncMode::Full,
            None,
            None,
        )
        .await
        .unwrap();
        drop(desktop);
        let mut prefs: Preferences =
            serde_json::from_slice(&fs::read(&settings_path).unwrap()).unwrap();
        prefs.retain_repositories();
        let desktop = open(prefs.clone());
        restore(&desktop, &client, prefs).await;
        tokio::time::timeout(Duration::from_secs(25), async {
            loop {
                poll_joins(&desktop, &client).await;
                if !desktop.preferences.lock().unwrap().pending[&id]
                    .progress
                    .lock()
                    .unwrap()
                    .backoff
                    .due()
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        })
        .await
        .unwrap();
        let list = folder_list(&desktop).await.unwrap();
        assert!(list[0].pending && list[0].join_error.is_none());
        // The issuer remains unavailable throughout recovery.
        let _share = member.serve();
        let check = async {
            loop {
                if fs::read(work.join("hello.txt")).is_ok_and(|bytes| bytes == b"hello") {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
        };
        tokio::select! {
            _ = crate::schedule(&desktop, &client) => panic!("scheduler stopped"),
            result = tokio::time::timeout(Duration::from_secs(40), check) => result.unwrap(),
        }
        let list = folder_list(&desktop).await.unwrap();
        assert_eq!(list.len(), 1);
        assert!(!list[0].pending);
        assert_eq!(list[0].index.as_ref().unwrap().files[0].path, "hello.txt");
        assert!(!fs::read_to_string(settings_path).unwrap().contains(&code));
        assert!(remove_share(&desktop, id.clone(), true).await.is_err());
        remove_share(&desktop, id, false).await.unwrap();
    });
}

#[test]
fn default_root_follows_storage() {
    let work = Path::new(r"C:\work");
    let view = PathBuf::from(r"C:\mount");
    let files = Some(StorageKind::Files);
    let blocks = Some(StorageKind::Blocks);
    assert_eq!(root_for(files, None, work, None).as_deref(), Some(work));
    assert!(root_for(blocks, None, work, None).is_none());
    assert!(root_for(files, blocks, work, None).is_none());
    assert!(root_for(None, None, work, None).is_none());
    for kind in [files, blocks] {
        assert_eq!(
            root_for(kind, None, work, Some(view.clone())).as_ref(),
            Some(&view)
        );
    }
}

#[test]
#[ignore = "temporarily registers an isolated working directory with Windows"]
fn working_tree_roundtrip() {
    use std::os::windows::process::CommandExt;
    let temp = tempfile::Builder::new()
        .prefix("rustsync-files-")
        .tempdir()
        .unwrap();
    let root = temp.path().canonicalize().unwrap();
    let source = root.join("source");
    let work = root.join("work");
    fs::create_dir(&source).unwrap();
    fs::create_dir(&work).unwrap();
    let local = work.join("local.txt");
    fs::write(&local, b"keep").unwrap();
    fs::create_dir(work.join("docs")).unwrap();
    fs::write(work.join("docs/note.txt"), b"note").unwrap();
    let mut data = vec![0u8; 2_100_003];
    blake3::Hasher::new().finalize_xof().fill(&mut data);
    fs::write(source.join("remote.bin"), &data).unwrap();
    fs::write(source.join("download.txt"), b"download").unwrap();
    fs::write(source.join("replace.txt"), b"old").unwrap();
    let _apt = Apartment::enter().unwrap();
    let key = root_id(&work).unwrap();
    eprintln!("temporary root: {}", work.display());
    tauri::async_runtime::block_on(async {
        let addr = "127.0.0.1:0".parse().unwrap();
        let server = Receiver::open_device(&root.join("server")).unwrap();
        let _node = server.start_peer(addr).await.unwrap();
        let origin = FolderReplica::open(&server, &source).unwrap();
        origin.initialize_files().unwrap();
        origin.create_repository().await.unwrap();
        let _share = origin.serve();
        let invite = origin
            .share_code(rustsync::ShareCodeKind::Temporary)
            .await
            .unwrap();
        let state = root.join("state");
        let client = Receiver::open_device(&state).unwrap();
        let _node2 = client.start_peer(addr).await.unwrap();
        let peer = FolderReplica::open(&client, &work).unwrap();
        peer.initialize_files().unwrap();
        peer.set_sync_mode(rustsync::SyncMode::Selective).unwrap();
        let pairing = peer.join_repository(&invite).await.unwrap();
        let id = Receiver::repository_id(&pairing).unwrap();
        let desktop = Desktop {
            settings_path: state.join("desktop.json"),
            preferences: Default::default(),
            listener: Default::default(),
            repositories: Default::default(),
            folder_changes: Default::default(),
            startup: tokio::sync::watch::channel(None).0,
        };
        desktop
            .register_folder(id.clone(), peer, pairing)
            .await
            .unwrap();
        super::super::finish_creation(&desktop, &id, Some(StorageKind::Files))
            .await
            .unwrap();
        let repo = desktop.repository(&id).await.unwrap();
        drop(repo.cloud.gate.lock().await);
        let status = handle_action(&desktop, id.clone(), "status".into(), None)
            .await
            .unwrap();
        assert!(
            status.automatic && status.connected && status.error.is_none(),
            "{:?}",
            status.error
        );
        assert_eq!(fs::read(&local).unwrap(), b"keep");
        assert_eq!(
            fs::metadata(&local).unwrap().file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0,
            0
        );
        let remote = work.join("remote.bin");
        let on_disk = || {
            Protected::open(&remote, CF_OPEN_FILE_FLAG_NONE)
                .unwrap()
                .inspect()
                .unwrap()
                .1
                .OnDiskDataSize
        };
        assert_eq!(on_disk(), 0);
        repo.sync(true).await.unwrap();
        rustsync::snapshots::create(&work).unwrap();
        assert_eq!(on_disk(), 0, "scan/snapshot hydrated a placeholder");
        let refresh = || async {
            handle_action(&desktop, id.clone(), "refresh".into(), None)
                .await
                .unwrap();
            drop(repo.cloud.gate.lock().await);
            assert_eq!(repo.cloud.status.lock().unwrap().1, None);
        };
        refresh().await;
        let run = |code: &str| {
            let result = std::process::Command::new("powershell.exe")
                .creation_flags(0x08000000)
                .args(["-NoProfile", "-NonInteractive", "-Command", code])
                .current_dir(&work)
                .output()
                .unwrap();
            assert!(
                result.status.success(),
                "{}",
                String::from_utf8_lossy(&result.stderr)
            );
            result.stdout
        };
        let inspect = |path: &Path| {
            Protected::open(path, CF_OPEN_FILE_FLAG_NONE)
                .unwrap()
                .details()
                .unwrap()
                .1
        };
        assert_eq!(inspect(&local).InSyncState, CF_IN_SYNC_STATE_IN_SYNC);
        assert!(inspect(&local).OnDiskDataSize > 0);
        assert_eq!(
            inspect(&work.join("docs")).InSyncState,
            CF_IN_SYNC_STATE_IN_SYNC
        );
        let internal = work.join(".RustSync");
        assert_eq!(inspect(&internal).PinState, CF_PIN_STATE_EXCLUDED);
        assert_ne!(
            fs::metadata(&internal).unwrap().file_attributes() & FILE_ATTRIBUTE_HIDDEN.0,
            0
        );
        let shell = run(
            r#"$ErrorActionPreference='Stop'; $f=(New-Object -ComObject Shell.Application).NameSpace($pwd.Path); foreach($n in 'local.txt','docs','.RustSync') { $f.ParseName($n).ExtendedProperty('System.StorageProviderState') }"#,
        );
        eprintln!("Shell states {:?}", String::from_utf8_lossy(&shell));
        assert_eq!(
            String::from_utf8_lossy(&shell)
                .split_whitespace()
                .collect::<Vec<_>>(),
            ["2", "2", "9"]
        );
        let set_pin = |path: &Path, value| {
            let h = Protected::open(path, CF_OPEN_FILE_FLAG_NONE).unwrap();
            unsafe { CfSetPinState(h.0, value, CF_SET_PIN_FLAG_NONE, None) }.unwrap();
        };
        set_pin(&local, CF_PIN_STATE_PINNED);
        refresh().await;
        assert!(
            repo.folder
                .cloud_index()
                .unwrap()
                .unwrap()
                .files
                .iter()
                .any(|f| f.path == "local.txt" && f.pinned)
        );
        repo.folder
            .set_policy("local.txt", rustsync::Availability::Offline)
            .unwrap();
        refresh().await;
        assert_ne!(inspect(&local).PinState, CF_PIN_STATE_PINNED);
        repo.folder
            .set_policy("local.txt", rustsync::Availability::Pinned)
            .unwrap();
        refresh().await;
        assert_eq!(inspect(&local).PinState, CF_PIN_STATE_PINNED);
        let output = run(
            "$ErrorActionPreference='Stop'; $s=[IO.File]::OpenRead((Join-Path $pwd 'remote.bin')); $s.Position=1048576; $s.ReadByte(); $s.Dispose()",
        );
        assert_eq!(
            String::from_utf8_lossy(&output).trim(),
            data[1048576].to_string()
        );
        assert!(on_disk() > 0 && on_disk() < data.len() as i64);
        repo.sync(true).await.unwrap();
        assert!(on_disk() < data.len() as i64);
        repo.folder.download("download.txt").await.unwrap();
        assert_eq!(fs::read(work.join("download.txt")).unwrap(), b"download");
        refresh().await;
        let downloaded = work.join("download.txt");
        assert_eq!(inspect(&downloaded).InSyncState, CF_IN_SYNC_STATE_IN_SYNC);
        set_pin(&downloaded, CF_PIN_STATE_UNPINNED);
        refresh().await;
        assert_eq!(inspect(&downloaded).OnDiskDataSize, 0);
        assert!(
            !repo
                .folder
                .index()
                .unwrap()
                .unwrap()
                .files
                .iter()
                .any(|f| f.path == "download.txt" && f.local)
        );
        fs::write(work.join("new.tmp"), b"atomic save").unwrap();
        fs::rename(work.join("new.tmp"), work.join("replace.txt")).unwrap();
        repo.sync(true).await.unwrap();
        let index = repo.folder.index().unwrap().unwrap();
        assert!(index.files.iter().any(|f| f.path == "replace.txt"
            && f.local
            && f.content_hash == blake3::hash(b"atomic save").to_string()));
        run(
            "$ErrorActionPreference='Stop'; $s=[IO.File]::OpenWrite((Join-Path $pwd 'remote.bin')); $s.WriteByte(42); $s.Dispose()",
        );
        refresh().await;
        repo.sync(true).await.unwrap();
        refresh().await;
        assert_eq!(inspect(&remote).InSyncState, CF_IN_SYNC_STATE_IN_SYNC);
        data[0] = 42;
        assert_eq!(
            blake3::hash(&fs::read(&remote).unwrap()),
            blake3::hash(&data)
        );
        assert!(
            repo.folder
                .index()
                .unwrap()
                .unwrap()
                .files
                .iter()
                .any(|f| f.path == "remote.bin"
                    && f.local
                    && f.content_hash == blake3::hash(&data).to_string())
        );
        super::super::change_pause(&desktop, &id, true)
            .await
            .unwrap();
        assert!(repo.paused());
        assert!(repo.sync(true).await.is_err());
        let prefs: super::super::Preferences =
            serde_json::from_slice(&fs::read(&desktop.settings_path).unwrap()).unwrap();
        assert!(prefs.paused.contains(&id));
        assert!(
            handle_action(&desktop, id.clone(), "status".into(), None)
                .await
                .unwrap()
                .paused
        );
        assert!(
            handle_action(&desktop, id.clone(), "refresh".into(), None)
                .await
                .is_err()
        );
        fs::write(&local, b"paused edit").unwrap();
        assert_ne!(inspect(&local).InSyncState, CF_IN_SYNC_STATE_IN_SYNC);
        // Normal process exit disconnects but keeps the Windows registration.
        // Reopening while paused must preserve the local edit and exclusion.
        drop(repo.cloud.connection.lock().unwrap().take());
        restore_root(&repo, None).await.unwrap();
        assert!(repo.paused());
        assert_eq!(fs::read(&local).unwrap(), b"paused edit");
        assert_ne!(inspect(&local).InSyncState, CF_IN_SYNC_STATE_IN_SYNC);
        assert_eq!(inspect(&internal).PinState, CF_PIN_STATE_EXCLUDED);
        super::super::change_pause(&desktop, &id, false)
            .await
            .unwrap();
        assert!(!repo.paused());
        repo.sync(true).await.unwrap();
        refresh().await;
        assert_eq!(inspect(&local).InSyncState, CF_IN_SYNC_STATE_IN_SYNC);
        repo.folder.set_sync_mode(rustsync::SyncMode::Full).unwrap();
        repo.sync(true).await.unwrap();
        refresh().await;
        fs::rename(work.join("docs"), work.join("renamed")).unwrap();
        fs::rename(work.join("replace.txt"), work.join("moved.txt")).unwrap();
        fs::remove_file(work.join("remote.bin")).unwrap();
        refresh().await;
        assert!(!work.join("remote.bin").exists() && !work.join("docs").exists());
        repo.sync(true).await.unwrap();
        refresh().await;
        assert_eq!(fs::read(work.join("renamed/note.txt")).unwrap(), b"note");
        assert_eq!(fs::read(work.join("moved.txt")).unwrap(), b"atomic save");
        assert!(!work.join("replace.txt").exists() && !work.join("docs").exists());
        assert!(!work.join("remote.bin").exists());
        assert_eq!(
            inspect(&work.join("renamed")).InSyncState,
            CF_IN_SYNC_STATE_IN_SYNC
        );
        // Without another reachable copy an Explorer release must be rejected.
        drop(_share);
        set_pin(&local, CF_PIN_STATE_UNPINNED);
        handle_action(&desktop, id.clone(), "refresh".into(), None)
            .await
            .unwrap();
        drop(repo.cloud.gate.lock().await);
        assert!(repo.cloud.status.lock().unwrap().1.is_some());
        assert_ne!(inspect(&local).PinState, CF_PIN_STATE_UNPINNED);
        assert_eq!(fs::read(&local).unwrap(), b"paused edit");
        stop(&desktop, &id, &repo, false).await.unwrap();
        assert_eq!(fs::read(&local).unwrap(), b"paused edit");
        assert_eq!(fs::read(work.join("moved.txt")).unwrap(), b"atomic save");
    });
    assert!(StorageProviderSyncRootManager::GetSyncRootInformationForId(&key).is_err());
}

#[test]
fn root_boundaries() {
    assert!(overlap(
        Path::new(r"\\?\D:\Sync"),
        Path::new(r"d:\sync\child")
    ));
    assert!(!overlap(Path::new(r"D:\Sync2"), Path::new(r"d:\sync")));
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    for invalid in [
        "../escape",
        "drive:stream",
        "a\\b",
        "/absolute",
        ".RustSync/index",
        "dir./file",
        "",
    ] {
        assert!(safe_parent(&root, invalid).is_err(), "{invalid}");
    }
    assert!(
        safe_parent(&root, "资料/example.bin")
            .unwrap()
            .starts_with(&root)
    );
    let hash = blake3::hash(b"one").to_string();
    assert_ne!(identity("a", &hash).unwrap(), identity("b", &hash).unwrap());
}

#[test]
#[ignore = "registers a temporary Windows Cloud Files sync root"]
fn explorer_roundtrip() {
    let tmp = tempfile::tempdir().unwrap();
    let view = tmp.path().join("view");
    fs::create_dir(&view).unwrap();
    let view = view.canonicalize().unwrap();
    let dir = tmp.path().join("source");
    fs::create_dir(&dir).unwrap();
    let mut data = vec![0u8; 2_100_003];
    blake3::Hasher::new().finalize_xof().fill(&mut data);
    fs::create_dir(dir.join("资料")).unwrap();
    fs::write(dir.join("资料/example.bin"), &data).unwrap();
    let _apt = Apartment::enter().unwrap();
    tauri::async_runtime::block_on(async {
        let device = Receiver::open_device(&tmp.path().join("device")).unwrap();
        let folder = FolderReplica::open(&device, &dir).unwrap();
        folder
            .set_storage_options(rustsync::StorageOptions {
                block_store: true,
                ..Default::default()
            })
            .unwrap();
        let pairing = folder.create_repository().await.unwrap();
        let addr = "127.0.0.1:0".parse().unwrap();
        let _server = device.start_peer(addr).await.unwrap();
        let _share = folder.serve();
        let client = Receiver::open_device(&tmp.path().join("second")).unwrap();
        let _client = client.start_peer(addr).await.unwrap();
        let work = tmp.path().join("selective");
        fs::create_dir(&work).unwrap();
        let peer = FolderReplica::open(&client, &work).unwrap();
        peer.set_sync_mode(rustsync::SyncMode::Selective).unwrap();
        let invite = folder
            .share_code(rustsync::ShareCodeKind::Temporary)
            .await
            .unwrap();
        let membership = peer.join_repository(&invite).await.unwrap();
        let repo = Arc::new(Repository::new(
            peer,
            super::super::RepositoryConfig {
                directory: work.clone(),
                pairing: membership,
            },
        ));
        repo.sync(true).await.unwrap();
        register_policy(
            &view,
            "legacy",
            true,
            StorageProviderHydrationPolicy::Full,
            false,
        )
        .unwrap();
        repo.cloud.test_roots.track(&view).unwrap();
        repo.cloud.hidden.store(true, Ordering::Relaxed);
        let key = root_id(&view).unwrap().to_string_lossy();
        let connection = Connection::connect(&repo, view.clone(), false).unwrap();
        assert!(!navigation::pinned(&key));
        assert_eq!(connection.refresh(&repo).unwrap(), 1);
        let path = view.join("资料/example.bin");
        let check = || {
            Protected::open(&path, CF_OPEN_FILE_FLAG_NONE)
                .unwrap()
                .inspect()
                .unwrap()
                .1
        };
        assert_eq!(check().OnDiskDataSize, 0);
        assert_eq!(fs::metadata(&path).unwrap().len(), data.len() as u64);
        let before = client.transfer_status().received_bytes;
        let mut reader = fs::File::open(&path).unwrap();
        let mut bytes = [0; 4096];
        reader.seek(SeekFrom::Start(1024 * 1024 + 4096)).unwrap();
        reader.read_exact(&mut bytes).unwrap();
        assert_eq!(&bytes[..], &data[1024 * 1024 + 4096..1024 * 1024 + 8192]);
        let received = client.transfer_status().received_bytes - before;
        eprintln!("4 KiB random read received {received} payload bytes");
        assert!(received > 0 && received < data.len() as u64);
        drop(reader);
        // A process without RustSync integration must be able to read it.
        use std::os::windows::process::CommandExt;
        let compare = std::process::Command::new(
            PathBuf::from(std::env::var_os("SystemRoot").unwrap()).join("System32/fc.exe"),
        )
        .creation_flags(0x08000000)
        .arg("/b")
        .arg("/offline") // fc skips cloud files by default.
        .arg(
            shell_path(&path)
                .unwrap()
                .to_string_lossy()
                .replace('/', "\\"),
        )
        .arg(dir.join("资料").join("example.bin"))
        .output()
        .unwrap();
        assert!(
            compare.status.success(),
            "external read failed: {:?}",
            compare
        );
        assert!(fs::read(&path).unwrap() == data);
        assert!(check().OnDiskDataSize > 0);
        let pin = |state| {
            let h = Protected::open(&path, CF_OPEN_FILE_FLAG_NONE).unwrap();
            unsafe { CfSetPinState(h.0, state, CF_SET_PIN_FLAG_NONE, None) }.unwrap();
            drop(h);
            connection.refresh(&repo).unwrap();
        };
        pin(CF_PIN_STATE_UNPINNED);
        assert_eq!(check().OnDiskDataSize, 0);
        pin(CF_PIN_STATE_PINNED);
        assert!(check().OnDiskDataSize > 0);
        assert!(fs::read(dir.join("资料/example.bin")).unwrap() == data);
        assert!(!work.join("资料/example.bin").exists());
        drop(connection);
        let connection = Connection::connect(&repo, view.clone(), false).unwrap();
        assert!(!navigation::pinned(&key));
        assert_eq!(connection.refresh(&repo).unwrap(), 1);
        let replacement = b"next revision";
        fs::write(dir.join("资料/example.bin"), replacement).unwrap();
        folder.sync(&pairing, true, true).await.unwrap();
        repo.sync(true).await.unwrap();
        tokio::task::block_in_place(|| connection.refresh(&repo)).unwrap();
        assert_eq!(fs::read(&path).unwrap().len(), replacement.len());
        assert_eq!(fs::read(&path).unwrap(), replacement);
        assert_eq!(check().PinState, CF_PIN_STATE_PINNED);
        let h = Protected::open(&path, CF_OPEN_FILE_FLAG_NONE).unwrap();
        unsafe { CfSetPinState(h.0, CF_PIN_STATE_UNPINNED, CF_SET_PIN_FLAG_NONE, None) }.unwrap();
        drop(h);
        connection.refresh(&repo).unwrap();
        assert_eq!(check().OnDiskDataSize, 0);
        folder
            .delete_everywhere(
                "资料/example.bin",
                &[(
                    "资料/example.bin".into(),
                    blake3::hash(replacement).to_string(),
                )]
                .into(),
            )
            .await
            .unwrap();
        folder.sync(&pairing, true, true).await.unwrap();
        repo.sync(true).await.unwrap();
        assert_eq!(connection.refresh(&repo).unwrap(), 0);
        assert!(!path.exists());
        assert!(!work.join("资料/example.bin").exists());
        drop(connection);
        repo.cloud.test_roots.finish().unwrap();
    });
}

#[test]
#[ignore = "registers a temporary Windows Cloud Files sync root"]
fn explorer_settings() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let work = root.join("work");
    let view = root.join("view");
    let state = root.join("state");
    fs::create_dir(&work).unwrap();
    fs::create_dir(&view).unwrap();
    fs::write(work.join("offline.txt"), "local copy").unwrap();
    fs::write(work.join("empty.txt"), b"").unwrap();
    fs::write(work.join("online.txt"), "remote copy").unwrap();
    let _apt = Apartment::enter().unwrap();
    tauri::async_runtime::block_on(async {
        let device = Receiver::open_device(&state).unwrap();
        let folder = FolderReplica::open(&device, &work).unwrap();
        let pairing = folder.create_repository().await.unwrap();
        let id = Receiver::repository_id(&pairing).unwrap();
        let desktop = Desktop {
            settings_path: state.join("desktop.json"),
            preferences: Default::default(),
            listener: Default::default(),
            repositories: Default::default(),
            folder_changes: Default::default(),
            startup: tokio::sync::watch::channel(None).0,
        };
        desktop
            .register_folder(id.clone(), folder, pairing)
            .await
            .unwrap();
        let repo = desktop.repository(&id).await.unwrap();
        repo.sync(true).await.unwrap();
        let action = |name: &str, dir| handle_action(&desktop, id.clone(), name.to_owned(), dir);
        assert!(action("enable", Some(work.clone())).await.is_err());
        fs::write(view.join("foreign.txt"), "keep").unwrap();
        assert!(action("enable", Some(view.clone())).await.is_err());
        assert_eq!(fs::read(view.join("foreign.txt")).unwrap(), b"keep");
        fs::remove_file(view.join("foreign.txt")).unwrap();
        let status = action("enable", Some(view.clone())).await.unwrap();
        assert!(status.connected);
        assert!(navigation::unregister_saved(&view, Some(false)).is_err());
        drop(repo.cloud.gate.lock().await);
        let status = action("status", None).await.unwrap();
        assert_eq!(status.error, None);
        assert_eq!(status.count, 3);
        assert!(fs::read(view.join("empty.txt")).unwrap().is_empty());
        let settings = || {
            serde_json::from_slice::<super::super::Preferences>(
                &fs::read(&desktop.settings_path).unwrap(),
            )
            .unwrap()
        };
        assert_eq!(settings().cloud_roots[&id], view);
        // A damaged, unrelated registration must not block this repository.
        let broken = root.join("broken");
        fs::create_dir(&broken).unwrap();
        let damaged = navigation::TestRoots::default();
        assert!(
            register_policy(
                &broken,
                "broken",
                true,
                StorageProviderHydrationPolicy::Partial,
                false
            )
            .unwrap()
        );
        damaged.track(&broken).unwrap();
        navigation::damage_test_pin(&broken);
        let key = root_id(&view).unwrap().to_string_lossy();
        navigation::update(&desktop, id.clone(), false)
            .await
            .unwrap();
        assert!(settings().hidden_roots.contains(&id));
        damaged.finish().unwrap();
        {
            use std::os::windows::fs::OpenOptionsExt;
            let _lock = fs::OpenOptions::new()
                .read(true)
                .share_mode(0)
                .open(&desktop.settings_path)
                .unwrap();
            assert!(
                navigation::update(&desktop, id.clone(), true)
                    .await
                    .is_err()
            );
            assert!(!navigation::pinned(&key));
        }
        // Another runtime has its own settings and no connection to A's view.
        let second_dir = root.join("second");
        fs::create_dir(&second_dir).unwrap();
        let second = Desktop {
            settings_path: second_dir.join("desktop.json"),
            preferences: Mutex::new(settings()),
            listener: Default::default(),
            repositories: Default::default(),
            folder_changes: Default::default(),
            startup: tokio::sync::watch::channel(None).0,
        };
        navigation::update(&second, id.clone(), true).await.unwrap();
        assert!(!navigation::pinned(&key));
        let alternate = root.join("alternate");
        fs::create_dir(&alternate).unwrap();
        let second_device = Receiver::open_device(&second_dir).unwrap();
        let other = FolderReplica::open(&second_device, &alternate).unwrap();
        let other_pairing = other.create_repository().await.unwrap();
        let other_id = Receiver::repository_id(&other_pairing).unwrap();
        second
            .register_folder(other_id.clone(), other, other_pairing)
            .await
            .unwrap();
        second
            .save(|prefs| {
                prefs.repositories.remove(&id);
                prefs.cloud_roots.remove(&id);
                prefs.cloud_roots.insert(other_id.clone(), view.clone());
            })
            .unwrap();
        // WinRT may still have a cached registration list. Query the live
        // filesystem before and after the competing instance attempts removal.
        let registered_file_id = || {
            let mut info = CF_SYNC_ROOT_BASIC_INFO::default();
            unsafe {
                CfGetSyncRootInfoByPath(
                    &shell_path(&view).unwrap(),
                    CF_SYNC_ROOT_INFO_BASIC,
                    std::ptr::from_mut(&mut info).cast(),
                    size_of_val(&info) as u32,
                    None,
                )
            }
            .unwrap();
            info.SyncRootFileId
        };
        let original_id = registered_file_id();
        let contender = second.repository(&other_id).await.unwrap();
        assert!(restore_root(&contender, Some(view.clone())).await.is_err());
        assert!(!navigation::pinned(&key));
        navigation::update(&second, other_id.clone(), false)
            .await
            .unwrap();
        navigation::update(&second, other_id.clone(), true)
            .await
            .unwrap();
        let failure = handle_action(&second, other_id.clone(), "disable".into(), None)
            .await
            .err()
            .unwrap();
        assert!(failure.contains("本实例未连接"), "{failure}");
        assert_eq!(
            second.preferences.lock().unwrap().cloud_roots[&other_id],
            view
        );
        assert!(action("forget", None).await.is_err());
        handle_action(&second, other_id.clone(), "forget".into(), None)
            .await
            .unwrap();
        assert!(
            !second
                .preferences
                .lock()
                .unwrap()
                .cloud_roots
                .contains_key(&other_id)
        );
        assert!(!navigation::pinned(&key));
        second
            .save(|prefs| {
                prefs
                    .cloud_roots
                    .insert(other_id.clone(), root.join("missing"));
            })
            .unwrap();
        handle_action(&second, other_id.clone(), "forget".into(), None)
            .await
            .unwrap();
        crate::remove_share(&second, other_id.clone(), false)
            .await
            .unwrap();
        assert!(
            !second
                .preferences
                .lock()
                .unwrap()
                .repositories
                .contains_key(&other_id)
        );
        assert_eq!(registered_file_id(), original_id);
        assert_eq!(fs::read(view.join("offline.txt")).unwrap(), b"local copy");
        assert!(action("status", None).await.unwrap().connected);
        assert!(unregister(&repo, &alternate).await.is_err());
        assert!(repo.cloud.connection.lock().unwrap().is_some());
        navigation::check_stale_write(&view);
        assert!(!navigation::pinned(&key));
        assert!(
            navigation::update(&second, key.clone(), true)
                .await
                .is_err()
        );
        assert!(settings().hidden_roots.contains(&id));

        // Retry a failed restore on an already connected root.
        let pin = navigation::damage_test_pin(&view);
        action("refresh", None).await.unwrap();
        assert!(repo.cloud.navigation_error.lock().unwrap().is_some());
        pin.set_u32("System.IsPinnedToNameSpaceTree", 1).unwrap();
        drop(pin);
        action("refresh", None).await.unwrap();
        drop(repo.cloud.gate.lock().await);
        assert!(repo.cloud.navigation_error.lock().unwrap().is_none());
        assert!(!navigation::pinned(&key));
        assert!(desktop.check_overlap(&view.join("sub")).is_err());
        let offline = view.join("offline.txt");
        assert_eq!(fs::read(&offline).unwrap(), b"local copy");
        navigation::update(&desktop, id.clone(), true)
            .await
            .unwrap();
        assert!(!settings().hidden_roots.contains(&id));
        assert!(navigation::pinned(&key));
        navigation::update(&desktop, id.clone(), false)
            .await
            .unwrap();
        // Windows removal succeeded but the settings transaction failed.
        {
            use std::os::windows::fs::OpenOptionsExt;
            let _lock = fs::OpenOptions::new()
                .read(true)
                .share_mode(0)
                .open(&desktop.settings_path)
                .unwrap();
            let error = action("disable", None).await.err().unwrap();
            assert!(error.contains("已注销目录"), "{error}");
        }
        assert_eq!(settings().cloud_roots[&id], view);
        assert!(!action("status", None).await.unwrap().connected);
        assert!(action("disable", None).await.is_err());
        let status = action("forget", None).await.unwrap();
        assert!(!status.connected && status.path.is_none());
        assert!(settings().cloud_roots.is_empty());
        assert_eq!(fs::read(&offline).unwrap(), b"local copy");
        assert!(!view.join("online.txt").exists());
        assert!(work.join("online.txt").exists());
        let view = root.join("packed");
        fs::create_dir(&view).unwrap();
        let offline = view.join("offline.txt");
        switch(&desktop, &id, StorageKind::Blocks).await.unwrap();
        assert!(action("status", None).await.unwrap().path.is_none());
        action("enable", Some(view.clone())).await.unwrap();
        drop(repo.cloud.gate.lock().await);
        assert!(!work.join("offline.txt").exists());
        fs::write(&offline, "new data").unwrap();
        // Interrupt extraction after the core records the pending layout.
        let obstruction = work.join("offline.txt");
        fs::create_dir(&obstruction).unwrap();
        let interrupted = switch(&desktop, &id, StorageKind::Files).await.unwrap_err();
        assert_eq!(
            repo.folder.pending_storage().unwrap(),
            Some(StorageKind::Files),
            "{interrupted}"
        );
        fs::remove_dir(&obstruction).unwrap();
        drop(repo.cloud.connection.lock().unwrap().take());
        assert!(action("forget", None).await.is_err());
        let blocked = switch(&desktop, &id, StorageKind::Files).await.unwrap_err();
        assert!(blocked.contains("重连原挂载"), "{blocked}");
        assert_eq!(
            repo.folder.storage_kind().unwrap(),
            Some(StorageKind::Blocks)
        );
        assert_eq!(
            repo.folder.pending_storage().unwrap(),
            Some(StorageKind::Files)
        );
        assert_eq!(settings().cloud_roots[&id], view);
        action("refresh", None).await.unwrap();
        drop(repo.cloud.gate.lock().await);
        let held = repo.cloud.connection.lock().unwrap().clone().unwrap();
        // A busy mount prevents cleanup after conversion, not the conversion itself.
        let error = switch(&desktop, &id, StorageKind::Files).await.unwrap_err();
        assert!(error.contains("存储已转换"), "{error}");
        assert_eq!(
            repo.folder.storage_kind().unwrap(),
            Some(StorageKind::Files)
        );
        assert!(settings().mount_cleanup.contains(&id));
        assert!(action("status", None).await.unwrap().cleanup_pending);
        drop(held);
        let saved = settings();
        assert!(
            switch(&desktop, &id, StorageKind::Files)
                .await
                .unwrap_err()
                .contains("存储已转换")
        );
        drop(repo.cloud.connection.lock().unwrap().take());
        let error = restore_saved_root(
            &repo,
            saved.cloud_roots.get(&id).cloned(),
            saved.mount_cleanup.contains(&id),
        )
        .await
        .unwrap_err();
        assert!(error.contains("处理旧挂载"));
        assert!(!action("status", None).await.unwrap().connected);
        action("refresh", None).await.unwrap();
        drop(repo.cloud.gate.lock().await);
        let status = action("disable", None).await.unwrap();
        assert!(!status.cleanup_pending && status.automatic);
        assert!(settings().mount_cleanup.is_empty());
        assert_eq!(fs::read(work.join("offline.txt")).unwrap(), b"new data");
        drop(repo.cloud.gate.lock().await);
        assert!(action("status", None).await.unwrap().automatic);
        stop(&desktop, &id, &repo, false).await.unwrap();
        assert!(settings().cloud_roots.is_empty());
        repo.cloud.test_roots.finish().unwrap();
        desktop.repositories.lock().await.remove(&id);
        drop(repo);
        // Rebuild the runtime from disk with no registered root.
        navigation::update(&desktop, id.clone(), true)
            .await
            .unwrap();
        navigation::update(&desktop, id.clone(), false)
            .await
            .unwrap();
        let saved = settings();
        assert!(saved.hidden_roots.contains(&id));
        crate::restore(&desktop, &device, saved).await;
        let restored = desktop.repository(&id).await.unwrap();
        drop(restored.cloud.gate.lock().await);
        assert!(action("status", None).await.unwrap().connected);
        assert!(!navigation::pinned(
            &root_id(&work).unwrap().to_string_lossy()
        ));
        stop(&desktop, &id, &restored, false).await.unwrap();
        restored.cloud.test_roots.finish().unwrap();
    });
}

#[test]
#[ignore = "registers a temporary Windows Cloud Files sync root"]
fn writable_blocks() {
    let tmp = tempfile::tempdir().unwrap();
    let base = tmp.path().canonicalize().unwrap();
    let work = base.join("repo");
    let view = base.join("view");
    fs::create_dir(&work).unwrap();
    fs::create_dir(&view).unwrap();
    fs::write(work.join("test.txt"), "initial").unwrap();
    let mut bytes = vec![0u8; 4 * 1024 * 1024 + 17];
    blake3::Hasher::new().finalize_xof().fill(&mut bytes);
    fs::write(work.join("doc.bin"), &bytes).unwrap();
    let _apt = Apartment::enter().unwrap();
    tauri::async_runtime::block_on(async {
        let device = Receiver::open_device(&base.join("state")).unwrap();
        let folder = FolderReplica::open(&device, &work).unwrap();
        folder.initialize_files().unwrap();
        let pairing = folder.create_repository().await.unwrap();
        folder
            .rebuild_storage(rustsync::StorageKind::Blocks)
            .unwrap();
        let repo = Arc::new(Repository::new(
            folder,
            super::super::RepositoryConfig {
                directory: work.clone(),
                pairing,
            },
        ));
        let conn = Connection::connect(&repo, view.clone(), true).unwrap();
        assert_eq!(conn.refresh(&repo).unwrap(), 2);
        // Partial overwrite must keep every untouched, never-hydrated page.
        let binary = view.join("doc.bin");
        {
            use std::io::Write;
            let mut editor = fs::OpenOptions::new().write(true).open(&binary).unwrap();
            editor.seek(SeekFrom::Start(65534)).unwrap();
            editor.write_all(b"edit").unwrap();
            editor.sync_all().unwrap();
            bytes[65534..65538].copy_from_slice(b"edit");
        }
        tokio::task::block_in_place(|| conn.refresh(&repo)).unwrap();
        let actual = fs::read(&binary).unwrap();
        let h = repo
            .folder
            .cloud_index()
            .unwrap()
            .unwrap()
            .files
            .into_iter()
            .find(|f| f.path == "doc.bin")
            .unwrap()
            .content_hash;
        assert_eq!(h, blake3::hash(&bytes).to_string());
        assert_eq!(blake3::hash(&actual), blake3::hash(&bytes));
        assert_eq!(
            rustsync::blocks::file_history_page(&work, "doc.bin", None)
                .unwrap()
                .history_count,
            1
        );
        assert!(!work.join("doc.bin").exists());
        let doc = view.join("test.txt");
        assert_eq!(fs::read(&doc).unwrap(), b"initial");
        *conn.last_check.lock().unwrap() = None;
        conn.refresh(&repo).unwrap();
        for t in conn.ctx.hydrated.lock().unwrap().values_mut() {
            *t -= Duration::from_secs(70);
        }
        *conn.last_check.lock().unwrap() = None;
        conn.refresh(&repo).unwrap();
        assert_eq!(
            Protected::open(&doc, CF_OPEN_FILE_FLAG_NONE)
                .unwrap()
                .inspect()
                .unwrap()
                .1
                .OnDiskDataSize,
            0
        );
        fs::write(&doc, "updated").unwrap();
        tokio::task::block_in_place(|| conn.refresh(&repo)).unwrap();
        assert_eq!(fs::read(&doc).unwrap(), b"updated");
        let extra = view.join("new.txt");
        fs::write(&extra, "created").unwrap();
        assert_eq!(conn.refresh(&repo).unwrap(), 3);
        assert_eq!(fs::read(&extra).unwrap(), b"created");
        repo.sync(true).await.unwrap();
        assert!(!work.join("new.txt").exists());
        assert!(!work.join("test.txt").exists());
        assert_eq!(
            rustsync::blocks::file_history_page(&work, "test.txt", None)
                .unwrap()
                .history_count,
            1
        );
        drop(conn);
        let conn = Connection::connect(&repo, view.clone(), false).unwrap();
        conn.refresh(&repo).unwrap();
        assert_eq!(fs::read(&doc).unwrap(), b"updated");
        assert_eq!(fs::read(&extra).unwrap(), b"created");
        let moved = view.join("sub").join("改名.txt");
        fs::create_dir(view.join("sub")).unwrap();
        external_move(&doc, &moved);
        tokio::task::block_in_place(|| conn.refresh(&repo)).unwrap();
        assert_eq!(fs::read(&moved).unwrap(), b"updated");
        assert!(!doc.exists());
        assert_eq!(
            rustsync::blocks::file_history_page(&work, "sub/改名.txt", None)
                .unwrap()
                .history_count,
            1
        );
        let renamed = view.join("renamed.bin");
        external_move(&binary, &renamed);
        drop(conn);
        let conn = Connection::connect(&repo, view.clone(), false).unwrap();
        tokio::task::block_in_place(|| conn.refresh(&repo)).unwrap();
        assert!(!binary.exists());
        assert_eq!(
            blake3::hash(&fs::read(&renamed).unwrap()),
            blake3::hash(&bytes)
        );
        let h = Protected::open(&renamed, CF_OPEN_FILE_FLAG_NONE).unwrap();
        unsafe { CfSetPinState(h.0, CF_PIN_STATE_UNPINNED, CF_SET_PIN_FLAG_NONE, None) }.unwrap();
        drop(h);
        conn.refresh(&repo).unwrap();
        assert!(repo.folder.view_deletes().unwrap().is_empty());
        assert!(renamed.exists());
        assert_eq!(
            Protected::open(&renamed, CF_OPEN_FILE_FLAG_NONE)
                .unwrap()
                .inspect()
                .unwrap()
                .1
                .OnDiskDataSize,
            0
        );
        external_delete(&renamed, &conn);
        conn.refresh(&repo).unwrap();
        let cancelled = repo.folder.view_deletes().unwrap();
        assert!(cancelled.contains_key("renamed.bin"));
        repo.folder
            .resolve_view_deletes(&view, &cancelled, false)
            .await
            .unwrap();
        *conn.last_check.lock().unwrap() = None;
        conn.refresh(&repo).unwrap();
        assert_eq!(
            blake3::hash(&fs::read(&renamed).unwrap()),
            blake3::hash(&bytes)
        );
        external_delete(&extra, &conn);
        conn.refresh(&repo).unwrap();
        let pending = repo.folder.view_deletes().unwrap();
        assert!(pending.contains_key("new.txt"));
        drop(conn);
        let conn = Connection::connect(&repo, view.clone(), false).unwrap();
        conn.refresh(&repo).unwrap();
        assert_eq!(repo.folder.view_deletes().unwrap(), pending);
        assert!(!extra.exists());
        repo.folder
            .resolve_view_deletes(&view, &pending, true)
            .await
            .unwrap();
        conn.refresh(&repo).unwrap();
        assert!(!extra.exists());
        assert_eq!(
            rustsync::snapshots::list(&work, true, None)
                .unwrap()
                .items
                .len(),
            1
        );
        // A quick edit and move before the next watcher tick must preserve
        // the edit and its previous versions, even for a case-only follow-up.
        fs::write(&moved, b"before moving").unwrap();
        let quick = view.join("Quick.txt");
        external_move(&moved, &quick);
        tokio::task::block_in_place(|| conn.refresh(&repo)).unwrap();
        assert_eq!(fs::read(&quick).unwrap(), b"before moving");
        let lower = view.join("quick.txt");
        fs::rename(&quick, &lower).unwrap();
        tokio::task::block_in_place(|| conn.refresh(&repo)).unwrap();
        assert_eq!(
            rustsync::blocks::file_history_page(&work, "quick.txt", None)
                .unwrap()
                .history_count,
            2
        );
        // Simulate termination after the signed rename is committed but
        // before Windows receives the destination identity.
        let moved = view.join("recovered.txt");
        external_move(&lower, &moved);
        repo.folder
            .move_view_file(
                "quick.txt",
                "recovered.txt",
                &blake3::hash(b"before moving").to_string(),
            )
            .await
            .unwrap();
        drop(conn);
        let conn = Connection::connect(&repo, view.clone(), false).unwrap();
        tokio::task::block_in_place(|| conn.refresh(&repo)).unwrap();
        assert_eq!(fs::read(&moved).unwrap(), b"before moving");
        assert!(repo.folder.view_moves().unwrap().is_empty());
        let outside = base.join("moved-out");
        external_move(&moved, &outside);
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(fs::read(&outside).unwrap(), b"before moving");
        conn.refresh(&repo).unwrap();
        assert!(
            repo.folder
                .view_deletes()
                .unwrap()
                .contains_key("recovered.txt")
        );
        assert!(!moved.exists());
        assert_eq!(repo.folder.index().unwrap().unwrap().files.len(), 2);
    });
}

fn external_move(from: &Path, to: &Path) {
    use std::os::windows::process::CommandExt;
    assert!(std::process::Command::new("powershell.exe")
        .creation_flags(0x08000000)
        .env("RUSTSYNC_TEST_FROM",from).env("RUSTSYNC_TEST_TO",to)
        .args(["-NoProfile","-NonInteractive","-Command","Move-Item -LiteralPath $env:RUSTSYNC_TEST_FROM -Destination $env:RUSTSYNC_TEST_TO -ErrorAction Stop"])
        .status().unwrap().success());
}

fn external_delete(path: &Path, conn: &Connection) {
    use std::os::windows::process::CommandExt;
    assert!(
        std::process::Command::new("powershell.exe")
            .creation_flags(0x08000000)
            .env("TEST_RUSTSYNC_PLACEHOLDER", path)
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                "Remove-Item -LiteralPath $env:TEST_RUSTSYNC_PLACEHOLDER -ErrorAction Stop"
            ])
            .status()
            .unwrap()
            .success()
    );
    for _ in 0..40 {
        if !conn.ctx.removed.lock().unwrap().is_empty() {
            break;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    assert_eq!(conn.ctx.removed.lock().unwrap().len(), 1);
}

#[test]
#[ignore = "registers a temporary Windows Cloud Files sync root"]
fn writable_directories() {
    let tmp = tempfile::tempdir().unwrap();
    let base = tmp.path().canonicalize().unwrap();
    let work = base.join("repo");
    let view = base.join("view");
    fs::create_dir(&work).unwrap();
    fs::create_dir(&view).unwrap();
    let _apt = Apartment::enter().unwrap();
    tauri::async_runtime::block_on(async {
        let device = Receiver::open_device(&base.join("state")).unwrap();
        let folder = FolderReplica::open(&device, &work).unwrap();
        folder.initialize_files().unwrap();
        let pairing = folder.create_repository().await.unwrap();
        folder
            .rebuild_storage(rustsync::StorageKind::Blocks)
            .unwrap();
        let repo = Arc::new(Repository::new(
            folder,
            super::super::RepositoryConfig {
                directory: work.clone(),
                pairing,
            },
        ));
        let conn = Connection::connect(&repo, view.clone(), true).unwrap();
        conn.refresh(&repo).unwrap();
        fs::create_dir_all(view.join("资料/空/末级")).unwrap();
        fs::create_dir_all(view.join("资料/文档")).unwrap();
        fs::create_dir_all(view.join("目标")).unwrap();
        fs::write(view.join("资料/文档/doc.txt"), b"contents").unwrap();
        tokio::task::block_in_place(|| conn.refresh(&repo)).unwrap();
        assert_eq!(repo.folder.projected_directories().unwrap().len(), 5);
        external_move(&view.join("资料"), &view.join("新名"));
        drop(conn);
        let conn = Connection::connect(&repo, view.clone(), false).unwrap();
        tokio::task::block_in_place(|| conn.refresh(&repo)).unwrap();
        assert!(
            repo.folder
                .cloud_index()
                .unwrap()
                .unwrap()
                .directories
                .contains(&"新名/空/末级".to_string())
        );
        external_move(&view.join("新名"), &view.join("目标/移动后"));
        tokio::task::block_in_place(|| conn.refresh(&repo)).unwrap();
        assert_eq!(
            fs::read(view.join("目标/移动后/文档/doc.txt")).unwrap(),
            b"contents"
        );
        let leaf = view.join("目标/移动后/空/末级");
        external_delete(&leaf, &conn);
        conn.refresh(&repo).unwrap();
        let expected = repo.folder.view_deletes().unwrap();
        assert_eq!(expected.len(), 1);
        repo.folder
            .resolve_view_deletes(&view, &expected, false)
            .await
            .unwrap();
        conn.refresh(&repo).unwrap();
        assert!(leaf.is_dir());

        // External recursive delete generates overlapping parent and child
        // completions. Only touch this test's verified temporary subtree.
        use std::os::windows::process::CommandExt;
        let tree = view.join("目标").join("移动后");
        assert_eq!(tree.canonicalize().unwrap(), tree);
        assert!(tree.starts_with(tmp.path().canonicalize().unwrap()));
        assert!(std::process::Command::new("powershell.exe")
            .creation_flags(0x08000000)
            .env("TEST_RUSTSYNC_VIEW",view.to_str().unwrap().trim_start_matches(r"\\?\"))
            .args(["-NoProfile","-NonInteractive","-Command",
                "$ErrorActionPreference='Stop'; $root=(Resolve-Path -LiteralPath $env:TEST_RUSTSYNC_VIEW).ProviderPath; $tree=Join-Path $root '目标\\移动后'; if((Resolve-Path -LiteralPath $tree).ProviderPath -ne $tree){throw 'unexpected test target'}; Remove-Item -LiteralPath $tree -Recurse -Force"])
            .status().unwrap().success());
        std::thread::sleep(Duration::from_millis(100));
        conn.refresh(&repo).unwrap();
        let review = repo.folder.view_deletes().unwrap();
        assert_eq!(review.len(), 5, "{review:?}");
        assert!(!tree.exists());
        repo.folder
            .resolve_view_deletes(&view, &review, true)
            .await
            .unwrap();
        conn.refresh(&repo).unwrap();
        assert_eq!(
            repo.folder.cloud_index().unwrap().unwrap().directories,
            ["目标"]
        );
        assert!(!tree.exists());
        let trash = rustsync::snapshots::list(&work, true, None).unwrap();
        assert_eq!(trash.items.len(), 1);
        let copy = work.join(rustsync::snapshots::recover(&work, trash.items[0].id).unwrap());
        assert!(copy.join("目标/移动后/空/末级").is_dir());
        assert_eq!(
            fs::read(copy.join("目标/移动后/文档/doc.txt")).unwrap(),
            b"contents"
        );
    });
}

#[test]
#[ignore = "requires ffmpeg and a Windows video thumbnail provider"]
fn video_cover_from_local_mp4() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("封面 测试.mp4");
    assert!(
        std::process::Command::new("ffmpeg")
            .args([
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=320x180:duration=2",
                "-c:v",
                "libx264"
            ])
            .arg(&path)
            .status()
            .unwrap()
            .success()
    );
    let bytes = video_cover(&path).unwrap();
    assert!(bytes.starts_with(&[255, 216, 255]) || bytes.starts_with(b"\x89PNG"));
}

#[test]
fn root_changes_are_exclusive_across_processes() {
    const CHILD: &str = "RUSTSYNC_TEST_MUTEX_PATH";
    if let Some(dir) = std::env::var_os(CHILD) {
        let path = PathBuf::from(dir);
        assert!(RootChange::acquire_for(&root_id(&path).unwrap(), 0).is_err());
        RootChange::acquire_for(&root_id(&path.join("other")).unwrap(), 0).unwrap();
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let id = root_id(tmp.path()).unwrap();
    let guard = RootChange::acquire(&id).unwrap();
    let child = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "cloud::tests::root_changes_are_exclusive_across_processes",
        ])
        .env(CHILD, tmp.path())
        .output()
        .unwrap();
    assert!(child.status.success(), "{child:?}");
    assert!(String::from_utf8_lossy(&child.stdout).contains("1 passed"));
    drop(guard);
    RootChange::acquire_for(&id, 0).unwrap();
}

#[test]
fn only_existing_content_requires_conversion_consent() {
    use crate::validate_creation;
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let packed = Some(StorageKind::Blocks);
    validate_creation(dir, packed, None).unwrap();
    fs::create_dir(dir.join(".RustSync")).unwrap();
    validate_creation(dir, packed, None).unwrap();
    fs::write(dir.join("doc"), b"keep").unwrap();
    assert_eq!(
        validate_creation(dir, packed, None).unwrap_err(),
        "BLOCK_CONVERSION_REQUIRED"
    );
    validate_creation(dir, packed, Some(true)).unwrap();
    validate_creation(dir, Some(StorageKind::Files), None).unwrap();
    assert_eq!(fs::read(dir.join("doc")).unwrap(), b"keep");
}

#[test]
fn stop_unmounted_blocks_preserves_storage() {
    stop_blocks(false, false);
}

#[test]
#[ignore = "registers a temporary Windows Cloud Files sync root"]
fn stop_mounted_blocks_imports_last_edit() {
    stop_blocks(true, false);
}

#[test]
#[ignore = "registers a temporary Windows Cloud Files sync root"]
fn delete_mounted_blocks_keeps_files_and_unregisters() {
    stop_blocks(true, true);
}

fn stop_blocks(mount: bool, delete: bool) {
    let tmp = tempfile::tempdir().unwrap();
    let base = tmp.path().canonicalize().unwrap();
    let work = base.join("work");
    let state = base.join("state");
    let view = base.join("view");
    fs::create_dir(&work).unwrap();
    fs::write(work.join("doc.txt"), b"original").unwrap();
    let _apt = Apartment::enter().unwrap();
    tauri::async_runtime::block_on(async {
        let device = Receiver::open_device(&state).unwrap();
        let folder = FolderReplica::open(&device, &work).unwrap();
        folder.initialize_files().unwrap();
        let pairing = folder.create_repository().await.unwrap();
        let id = Receiver::repository_id(&pairing).unwrap();
        let desktop = Desktop {
            settings_path: state.join("desktop.json"),
            preferences: Default::default(),
            listener: Default::default(),
            repositories: Default::default(),
            folder_changes: Default::default(),
            startup: tokio::sync::watch::channel(None).0,
        };
        desktop
            .register_folder(id.clone(), folder, pairing)
            .await
            .unwrap();
        crate::finish_creation(&desktop, &id, Some(StorageKind::Blocks))
            .await
            .unwrap();
        let repo = desktop.repository(&id).await.unwrap();
        assert!(repo.cloud.connection.lock().unwrap().is_none());
        assert!(!work.join("doc.txt").exists());
        if mount {
            fs::create_dir(&view).unwrap();
            handle_action(&desktop, id.clone(), "enable".into(), Some(view.clone()))
                .await
                .unwrap();
            drop(repo.cloud.gate.lock().await);
            assert_eq!(fs::read(view.join("doc.txt")).unwrap(), b"original");
            fs::write(view.join("doc.txt"), b"intermediate").unwrap();
            let detached = handle_action(&desktop, id.clone(), "disable".into(), None)
                .await
                .unwrap();
            assert!(detached.path.is_none() && !detached.connected);
            assert!(!repo.paused());
            assert_eq!(fs::read(view.join("doc.txt")).unwrap(), b"intermediate");
            let second = base.join("another-view");
            fs::create_dir(&second).unwrap();
            handle_action(&desktop, id.clone(), "enable".into(), Some(second.clone()))
                .await
                .unwrap();
            drop(repo.cloud.gate.lock().await);
            assert_eq!(fs::read(second.join("doc.txt")).unwrap(), b"intermediate");
            fs::write(second.join("doc.txt"), b"last edit").unwrap();
        }
        crate::remove_local(
            &desktop,
            id.clone(),
            false,
            delete.then(|| work.clone()),
            |_| {},
        )
        .await
        .unwrap();
        assert!(desktop.repository(&id).await.is_err());
        assert!(repo.paused());
        assert!(repo.cloud.connection.lock().unwrap().is_none());
        assert!(desktop.preferences.lock().unwrap().cloud_roots.is_empty());
        if delete {
            assert!(!work.join(".RustSync").exists());
            assert_eq!(fs::read(work.join("doc.txt")).unwrap(), b"last edit");
            assert_eq!(
                fs::read(base.join("another-view/doc.txt")).unwrap(),
                b"last edit"
            );
            repo.cloud.test_roots.finish().unwrap();
            return;
        }
        assert_eq!(
            repo.folder.storage_kind().unwrap(),
            Some(StorageKind::Blocks)
        );
        assert!(!work.join("doc.txt").exists());
        assert_eq!(rustsync::blocks::verify(&work).unwrap().damaged, 0);
        let expected = if mount {
            b"last edit" as &[u8]
        } else {
            b"original"
        };
        let index = repo.folder.cloud_index().unwrap().unwrap();
        assert_eq!(
            index.files[0].content_hash,
            blake3::hash(expected).to_string()
        );
        if mount {
            assert_eq!(
                fs::read(base.join("another-view/doc.txt")).unwrap(),
                expected
            );
            repo.cloud.test_roots.finish().unwrap();
        }
        repo.folder.rebuild_storage(StorageKind::Files).unwrap();
        assert_eq!(fs::read(work.join("doc.txt")).unwrap(), expected);
    });
}

#[test]
fn remove_local_packed_repository_preserves_files_and_rejects_stale_targets() {
    let tmp = tempfile::tempdir().unwrap();
    let base = tmp.path().canonicalize().unwrap();
    let work = base.join("work");
    let state = base.join("state");
    fs::create_dir(&work).unwrap();
    fs::write(work.join("doc.txt"), b"original").unwrap();
    tauri::async_runtime::block_on(async {
        let device = Receiver::open_device(&state).unwrap();
        let folder = FolderReplica::open(&device, &work).unwrap();
        folder.initialize_files().unwrap();
        let pairing = folder.create_repository().await.unwrap();
        let id = Receiver::repository_id(&pairing).unwrap();
        let desktop = Desktop {
            settings_path: state.join("desktop.json"),
            preferences: Default::default(),
            listener: Default::default(),
            repositories: Default::default(),
            folder_changes: Default::default(),
            startup: tokio::sync::watch::channel(None).0,
        };
        desktop
            .register_folder(id.clone(), folder, pairing)
            .await
            .unwrap();
        crate::finish_creation(&desktop, &id, Some(StorageKind::Blocks))
            .await
            .unwrap();
        let delete = |path| crate::remove_local(&desktop, id.clone(), false, Some(path), |_| {});
        assert!(delete(base.clone()).await.is_err());
        assert!(!desktop.repository(&id).await.unwrap().paused());
        fs::write(work.join("doc.txt"), b"conflict").unwrap();
        assert!(delete(work.clone()).await.is_err());
        assert!(work.join(".RustSync").is_dir());
        assert_eq!(fs::read(work.join("doc.txt")).unwrap(), b"conflict");
        assert!(desktop.repository(&id).await.unwrap().paused());
        fs::rename(work.join("doc.txt"), work.join("extra.txt")).unwrap();
        delete(work.clone()).await.unwrap();
        assert!(!work.join(".RustSync").exists());
        assert_eq!(fs::read(work.join("doc.txt")).unwrap(), b"original");
        assert_eq!(fs::read(work.join("extra.txt")).unwrap(), b"conflict");
        assert_eq!(fs::read_dir(&work).unwrap().count(), 2);
        assert!(desktop.repository(&id).await.is_err());
        assert!(desktop.preferences.lock().unwrap().repositories.is_empty());
    });
}

#[test]
#[ignore = "registers a temporary Windows Cloud Files sync root"]
fn delete_plain_repository_preserves_working_files() {
    let tmp = tempfile::tempdir().unwrap();
    let base = tmp.path().canonicalize().unwrap();
    let work = base.join("work");
    let state = base.join("state");
    fs::create_dir(&work).unwrap();
    fs::write(work.join("doc.txt"), b"keep").unwrap();
    let _apt = Apartment::enter().unwrap();
    tauri::async_runtime::block_on(async {
        let device = Receiver::open_device(&state).unwrap();
        let folder = FolderReplica::open(&device, &work).unwrap();
        folder.initialize_files().unwrap();
        let pairing = folder.create_repository().await.unwrap();
        let id = Receiver::repository_id(&pairing).unwrap();
        let desktop = Desktop {
            settings_path: state.join("desktop.json"),
            preferences: Default::default(),
            listener: Default::default(),
            repositories: Default::default(),
            folder_changes: Default::default(),
            startup: tokio::sync::watch::channel(None).0,
        };
        desktop
            .register_folder(id.clone(), folder, pairing)
            .await
            .unwrap();
        crate::finish_creation(&desktop, &id, Some(StorageKind::Files))
            .await
            .unwrap();
        let repo = desktop.repository(&id).await.unwrap();
        drop(repo.cloud.gate.lock().await);
        assert!(repo.cloud.connection.lock().unwrap().is_some());
        navigation::update(&desktop, id.clone(), false)
            .await
            .unwrap();
        crate::remove_local(&desktop, id.clone(), false, Some(work.clone()), |_| {})
            .await
            .unwrap();
        assert!(desktop.preferences.lock().unwrap().hidden_roots.is_empty());
        assert_eq!(fs::read(work.join("doc.txt")).unwrap(), b"keep");
        assert!(!work.join(".RustSync").exists());
        assert!(desktop.repository(&id).await.is_err());
        repo.cloud.test_roots.finish().unwrap();
    });
}
