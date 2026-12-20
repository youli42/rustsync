use rustsync::{Receiver, ShareCodeKind};
use std::fs;

#[tokio::test]
async fn resume_after_reopen_and_retry_corrupt_checkpoint() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let source = root.join("source");
    fs::create_dir(&source).unwrap();
    let state = root.join("client");
    let server = Receiver::open(&root.join("owner")).unwrap();
    let data = vec![17; 512 * 1024];
    fs::write(source.join("file"), &data).unwrap();
    let share = server
        .create_share(&source, "127.0.0.1:0".parse().unwrap())
        .await
        .unwrap();
    let code = share.share_code(ShareCodeKind::Permanent).await.unwrap();
    let receiver = Receiver::open(&state).unwrap();
    receiver.sync(&code).await.unwrap();
    drop(receiver);
    fs::create_dir_all(state.join("cache")).unwrap();
    let partial = state
        .join("cache")
        .join(format!("{}.partial", blake3::hash(&data).to_hex()));
    let interrupted = partial.with_extension("receiving");
    for (checkpoint, prefix, bytes) in [
        #[cfg(windows)]
        (&interrupted, &data[..32768], data.len() - 32768),
        (&partial, &data[..65536], data.len() - 65536),
        (&partial, &[99; 4096][..], 2 * data.len() - 4096),
    ] {
        fs::write(checkpoint, prefix).unwrap();
        let receiver = Receiver::open(&state).unwrap();
        let (file, received) = receiver.get_with_stats("file").await.unwrap();
        assert_eq!(received, bytes as u64);
        assert_eq!(fs::read(file).unwrap(), data);
        assert!(!partial.exists());
        assert!(!interrupted.exists());
        receiver.release("file").unwrap();
    }
}
