use super::*;
use crate::{FolderReplica, Receiver, ShareCodeKind, StorageKind, StorageOptions, blocks};
use std::sync::{LazyLock, Mutex};

static FAULTS: LazyLock<Mutex<BTreeMap<PathBuf, (Fault, usize)>>> = LazyLock::new(Default::default);

#[derive(Clone, Copy, Debug)]
pub(super) enum Fault {
    Manifest,
    Body,
    Pause,
    Disconnect,
}

pub(super) fn fault(content: &Content<'_>) -> Option<(Fault, usize)> {
    let Content::Replica(state, _) = content else {
        return None;
    };
    let mut map = FAULTS.lock().unwrap();
    let (fault, hits) = map.get_mut(*state)?;
    *hits += 1;
    Some((*fault, 0))
}

pub(super) async fn interrupt(fault: &mut Option<(Fault, usize)>, body: Option<()>) -> Result<()> {
    if let Some((kind, count)) = fault {
        match (&*kind, body, *count) {
            (Fault::Manifest, None, _)
            | (Fault::Body, Some(()), 0)
            | (Fault::Pause, Some(()), 2) => tokio::time::sleep(Duration::from_secs(30)).await,
            (Fault::Disconnect, Some(()), 2) => anyhow::bail!("simulated disconnect"),
            (_, Some(()), _) => *count += 1,
            _ => {}
        }
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn stalled_replica_is_replaced_without_waiting_again_on_next_batch() -> Result<()> {
    for kind in [
        Fault::Manifest,
        Fault::Body,
        Fault::Pause,
        Fault::Disconnect,
    ] {
        let tmp = tempfile::tempdir()?;
        let [src, copy, dst] = ["src", "copy", "dst"].map(|n| tmp.path().join(n));
        for dir in [&src, &copy, &dst] {
            fs::create_dir(dir)?;
        }
        let mut hashes = Vec::new();
        for i in 0..COUNT + 2 {
            let mut data = vec![0; 64 * 1024];
            blake3::Hasher::new()
                .update(&i.to_le_bytes())
                .finalize_xof()
                .fill(&mut data);
            hashes.push(blake3::hash(&data).to_string());
            fs::write(src.join(format!("file{i:02}")), data)?;
        }
        let [a, b, c] = ["a", "b", "c"].map(|n| Receiver::open(&tmp.path().join(n)).unwrap());
        let bind = "127.0.0.1:0".parse()?;
        let _a = a.start_peer(bind).await?;
        let _b = b.start_peer(bind).await?;
        let _c = c.start_peer(bind).await?;
        let host = a.host_folder(&src).await?;
        let opts = StorageOptions {
            block_store: true,
            history_limit: 3,
            ..Default::default()
        };
        host.set_storage_options(opts)?;
        let code = host.share_code(ShareCodeKind::Permanent).await?;
        let replica = FolderReplica::open(&b, &copy)?;
        replica.set_storage_options(opts)?;
        replica.sync(&code, true, true).await?;
        let _serve = replica.serve();
        let target = FolderReplica::open(&c, &dst)?;
        target.rebuild_storage(StorageKind::Blocks)?;
        let state = copy.canonicalize()?.join(".RustSync");
        FAULTS.lock().unwrap().insert(state.clone(), (kind, 0));
        let start = std::time::Instant::now();
        let report = timeout(
            Duration::from_secs(15),
            Box::pin(target.sync(&code, true, true)),
        )
        .await??;
        let hits = FAULTS.lock().unwrap().remove(&state).unwrap().1;
        eprintln!(
            "{kind:?} {:?} hits={hits} bytes={}",
            start.elapsed(),
            report.downloaded_bytes
        );
        assert_eq!(hits, 1, "{kind:?}");
        assert_eq!(report.downloaded_bytes, hashes.len() as u64 * 65536);
        assert_eq!(blocks::verify(&dst)?.damaged, 0);
        let db = rusqlite::Connection::open(dst.join(".RustSync/blocks.sqlite3"))?;
        let got = db
            .prepare("SELECT hash FROM versions WHERE current=1 ORDER BY path")?
            .query_map([], |r| r.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        assert_eq!(got, hashes);
    }
    Ok(())
}
