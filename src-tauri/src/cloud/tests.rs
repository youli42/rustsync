use super::*;
use rustsync::{FolderReplica, Receiver};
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
    struct Cleanup(HSTRING);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = StorageProviderSyncRootManager::Unregister(&self.0);
        }
    }
    let _cleanup = Cleanup(root_id(&view).unwrap());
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
        register_policy(&view, "legacy", true, StorageProviderHydrationPolicy::Full).unwrap();
        let connection = Connection::connect(&repo, view.clone(), false).unwrap();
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
    struct Cleanup(HSTRING);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = StorageProviderSyncRootManager::Unregister(&self.0);
        }
    }
    let _cleanup = Cleanup(root_id(&view).unwrap());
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
        assert!(desktop.check_overlap(&view.join("sub")).is_err());
        let offline = view.join("offline.txt");
        assert_eq!(fs::read(&offline).unwrap(), b"local copy");
        let status = action("disable", None).await.unwrap();
        assert!(!status.connected && status.path.is_none());
        assert!(settings().cloud_roots.is_empty());
        assert_eq!(fs::read(&offline).unwrap(), b"local copy");
        assert!(!view.join("online.txt").exists());
        assert!(work.join("online.txt").exists());
        let view = root.join("packed");
        fs::create_dir(&view).unwrap();
        let _packed_cleanup = Cleanup(root_id(&view).unwrap());
        let offline = view.join("offline.txt");
        switch(&desktop, &id, StorageKind::Blocks, Some(view.clone()))
            .await
            .unwrap();
        drop(repo.cloud.gate.lock().await);
        assert!(action("disable", None).await.is_err());
        assert!(!work.join("offline.txt").exists());
        fs::write(&offline, "new data").unwrap();
        switch(&desktop, &id, StorageKind::Files, None)
            .await
            .unwrap();
        assert_eq!(fs::read(work.join("offline.txt")).unwrap(), b"new data");
        assert!(settings().cloud_roots.is_empty());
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
    struct Cleanup(HSTRING);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = StorageProviderSyncRootManager::Unregister(&self.0);
        }
    }
    let _cleanup = Cleanup(root_id(&view).unwrap());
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
    struct Cleanup(HSTRING);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = StorageProviderSyncRootManager::Unregister(&self.0);
        }
    }
    let _cleanup = Cleanup(root_id(&view).unwrap());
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
