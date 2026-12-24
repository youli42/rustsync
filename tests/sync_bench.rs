//! 使用固定种子、独立临时目录与回环网络。见 scripts/sync_bench.py。
use anyhow::{Result, ensure};
use rustsync::{FolderReplica, Receiver, ShareCodeKind, StorageKind, StorageOptions, blocks};
use std::{fs, time::Instant};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "本地性能基准"]
async fn first_sync() -> Result<()> {
    let scenario = std::env::var("RS_SCENARIO").unwrap_or_else(|_| "single".into());
    let tmp = tempfile::tempdir()?;
    let [src, cache, dst] = ["src", "cache", "dst"].map(|s| tmp.path().join(s));
    for p in [&src, &cache, &dst] {
        fs::create_dir(p)?;
    }
    let size = |i: usize| match scenario.as_str() {
        "small" => 1024 + ((i * 3253) % 126) * 1024,
        "large" => 16 * 1024 * 1024,
        _ => (220 + (i * 137) % 769) * 1024,
    };
    let count = match scenario.as_str() {
        "small" => 1000,
        "large" => 2,
        "smoke" => 3,
        _ => 58,
    };
    let mut hashes = Vec::new();
    for i in 0..count {
        let mut body = vec![0; size(i)];
        blake3::Hasher::new()
            .update(&(i as u64).to_le_bytes())
            .finalize_xof()
            .fill(&mut body);
        hashes.push(blake3::hash(&body));
        fs::write(src.join(format!("{i:05}.bin")), body)?;
    }
    let [a, b, c] = ["a", "b", "c"].map(|s| Receiver::open(&tmp.path().join(s)).unwrap());
    let bind = "127.0.0.1:0".parse()?;
    let _an = a.start_peer(bind).await?;
    let bn = b.start_peer(bind).await?;
    let _cn = c.start_peer(bind).await?;
    let origin = a.host_folder(&src).await?;
    let options = StorageOptions {
        block_store: true,
        history_limit: 3,
        ..Default::default()
    };
    origin.set_storage_options(options)?;
    let code = origin.share_code(ShareCodeKind::Permanent).await?;
    let first = FolderReplica::open(&b, &cache)?;
    let second = FolderReplica::open(&c, &dst)?;
    second.rebuild_storage(StorageKind::Blocks)?;
    let mut registration = None;
    if matches!(scenario.as_str(), "dual" | "slow") {
        first.set_storage_options(options)?;
        first.sync(&code, true, true).await?;
        registration = Some(first.serve());
        if scenario == "slow" {
            bn.stop().await?;
        }
    }
    eprintln!("RS_BEGIN");
    let start = Instant::now();
    let report = second.sync(&code, true, true).await?;
    let micros = start.elapsed().as_micros();
    eprintln!(
        "RS_END {micros} {} {}",
        report.files, report.downloaded_bytes
    );
    ensure!(report.files == count);
    ensure!(blocks::verify(&dst)?.damaged == 0);
    let db = rusqlite::Connection::open(dst.join(".RustSync/blocks.sqlite3"))?;
    for (i, hash) in hashes.iter().enumerate() {
        let actual: String = db.query_row(
            "SELECT hash FROM versions WHERE current=1 AND path=?1",
            [format!("{i:05}.bin")],
            |r| r.get(0),
        )?;
        ensure!(actual == hash.to_hex().as_str());
    }
    drop(registration);
    Ok(())
}
