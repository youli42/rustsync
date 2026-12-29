include!("../../../../tests/support/case29.rs");
use super::*;
use crate::{FolderReplica, Receiver, ShareCodeKind, StorageKind, StorageOptions, blocks};
use std::sync::{LazyLock, Mutex};

static FAULTS: LazyLock<Mutex<BTreeMap<PathBuf, (Fault, usize)>>> = LazyLock::new(Default::default);

// 同一进程内跨任务计时，不把日志管道的缓冲延迟计入接管耗时。
pub(super) fn micros() -> u128 {
    static BASE: LazyLock<std::time::Instant> = LazyLock::new(std::time::Instant::now);
    BASE.elapsed().as_micros()
}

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

#[derive(Debug)]
pub(in crate::network) struct Disconnect;
impl std::fmt::Display for Disconnect {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("simulated disconnect")
    }
}
impl std::error::Error for Disconnect {}

pub(super) async fn interrupt(fault: &mut Option<(Fault, usize)>, body: Option<()>) -> Result<()> {
    if let Some((kind, count)) = fault {
        match (&*kind, body, *count) {
            (Fault::Manifest, None, _)
            | (Fault::Body, Some(()), 0)
            | (Fault::Pause, Some(()), 2) => {
                eprintln!("RS_FAULT {kind:?} {count} {}", micros());
                tokio::time::sleep(Duration::from_secs(30)).await
            }
            (Fault::Disconnect, Some(()), 2) => {
                eprintln!("RS_FAULT {kind:?} {count} {}", micros());
                return Err(Disconnect.into());
            }
            (_, Some(()), _) => *count += 1,
            _ => {}
        }
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn stalled_replica_is_replaced_without_waiting_again_on_next_batch() -> Result<()> {
    run_faults(
        false,
        &[
            Fault::Manifest,
            Fault::Body,
            Fault::Pause,
            Fault::Disconnect,
        ],
    )
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
#[ignore = "58-file failover benchmark"]
async fn full_sync_fault() -> Result<()> {
    let kind = match std::env::var("RS_FAULT")?.as_str() {
        "manifest" => Fault::Manifest,
        "body" => Fault::Body,
        "pause" => Fault::Pause,
        "disconnect" => Fault::Disconnect,
        _ => anyhow::bail!("unknown RS_FAULT"),
    };
    run_faults(true, &[kind]).await
}

async fn run_faults(full: bool, kinds: &[Fault]) -> Result<()> {
    for &kind in kinds {
        let tmp = tempfile::tempdir()?;
        let [src, copy, dst] = ["src", "copy", "dst"].map(|n| tmp.path().join(n));
        for dir in [&src, &copy, &dst] {
            fs::create_dir(dir)?;
        }
        let mut hashes = Vec::new();
        let mut total = 0u64;
        for i in 0..if full { 58 } else { COUNT + 2 } {
            let size = if full { case_size(i) } else { 64 * 1024 };
            total += size as u64;
            let mut data = vec![0; size];
            blake3::Hasher::new()
                .update(&(i as u64).to_le_bytes())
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
        // Do not race the registration worker's first announcement. A
        // publisher-only download would never exercise the injected fault.
        if !full {
            b.in_folder(&copy)?.announce_peer(0).await?;
        }
        let target = FolderReplica::open(&c, &dst)?;
        target.rebuild_storage(StorageKind::Blocks)?;
        let state = copy.canonicalize()?.join(".RustSync");
        FAULTS.lock().unwrap().insert(state.clone(), (kind, 0));
        let primary = a.transfer_status().sent_bytes;
        let secondary = b.transfer_status().sent_bytes;
        eprintln!("RS_BEGIN");
        let start = std::time::Instant::now();
        let report = timeout(
            Duration::from_secs(15),
            Box::pin(target.sync(&code, true, true)),
        )
        .await??;
        eprintln!(
            "RS_END {} {} {} {} {}",
            start.elapsed().as_micros(),
            report.files,
            report.downloaded_bytes,
            a.transfer_status().sent_bytes - primary,
            b.transfer_status().sent_bytes - secondary
        );
        let hits = FAULTS.lock().unwrap().remove(&state).unwrap().1;
        eprintln!(
            "{kind:?} {:?} hits={hits} bytes={}",
            start.elapsed(),
            report.downloaded_bytes
        );
        assert_eq!(hits, 1, "{kind:?}");
        assert_eq!(report.files, hashes.len());
        assert_eq!(report.downloaded_bytes, total);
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
