use rustsync::{FolderReplica, Receiver, ShareCodeKind};
use std::{collections::BTreeMap, fs};

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn invite_edit_rename_delete_and_reconcile_without_creator() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let device = |id: &str| Receiver::open(&root.join(id)).unwrap();
    let a = device("a");
    let b = device("b");
    let c = device("c");
    let d = device("d");
    let addr = "127.0.0.1:0".parse().unwrap();
    let node = a.start_peer(addr).await.unwrap();
    let old = node.bound();
    let _bn = b.start_peer(addr).await.unwrap();
    let _cn = c.start_peer(addr).await.unwrap();
    for path in ["A-files", "B-files", "C-files", "D-files"] {
        fs::create_dir(root.join(path)).unwrap();
    }
    let source = root.join("A-files");
    fs::write(source.join("edit.txt"), "original").unwrap();
    fs::write(source.join("remove.txt"), "old").unwrap();
    fs::write(source.join("name.txt"), "rename").unwrap();
    let share = a.host_folder(&source).await.unwrap();
    let code = share.share_code(ShareCodeKind::Permanent).await.unwrap();
    let fb = FolderReplica::open(&b, &root.join("B-files")).unwrap();
    fb.sync(&code, true, false).await.unwrap();
    let pairing = fb.index().unwrap().unwrap().peer;
    let _bs = fb.serve();
    node.stop().await.unwrap();
    fs::write(fb.directory.join("edit.txt"), "offline").unwrap();
    fs::write(fb.directory.join("new.txt"), "new").unwrap();
    fb.sync(&pairing, true, true).await.unwrap();
    fb.rename("name.txt", "renamed.txt").await.unwrap();
    let expected = BTreeMap::from([(
        "remove.txt".to_owned(),
        blake3::hash(b"old").to_hex().to_string(),
    )]);
    fb.delete_everywhere("remove.txt", &expected).await.unwrap();
    let invite = fb.share_code(ShareCodeKind::Temporary).await.unwrap();
    let fc = FolderReplica::open(&c, &root.join("C-files")).unwrap();
    fc.sync(&invite, true, false).await.unwrap();
    let _cs = fc.serve();
    let fd = FolderReplica::open(&d, &root.join("D-files")).unwrap();
    assert!(fd.join_directory(&invite).await.is_err());
    let check = |dir: &std::path::Path| {
        assert_eq!(fs::read(dir.join("edit.txt")).unwrap(), b"offline");
        assert_eq!(fs::read(dir.join("new.txt")).unwrap(), b"new");
        assert_eq!(fs::read(dir.join("renamed.txt")).unwrap(), b"rename");
        assert!(!dir.join("remove.txt").exists());
        assert!(!dir.join("name.txt").exists());
    };
    check(&fc.directory);
    fs::write(fc.directory.join("other.txt"), "via c").unwrap();
    fc.sync(&pairing, true, true).await.unwrap();
    fb.sync(&pairing, true, true).await.unwrap();
    assert_eq!(fs::read(fb.directory.join("other.txt")).unwrap(), b"via c");
    let _an = a.start_peer(old).await.unwrap();
    fc.sync(&pairing, true, true).await.unwrap();
    check(&source);
    assert_eq!(fs::read(source.join("other.txt")).unwrap(), b"via c");
    fb.sync(&pairing, true, true).await.unwrap();
    check(&fb.directory);
}
