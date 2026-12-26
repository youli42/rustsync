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
        "large" | "edit" | "resume" => 16 * 1024 * 1024,
        _ if i == 0 => 220 * 1024,
        _ if i == 1 => 988 * 1024,
        _ => {
            let spread = (i / 2 * 137) % 291;
            (if i.is_multiple_of(2) {
                511 - spread
            } else {
                511 + spread
            }) * 1024
                + if i == 57 { 15729 } else { 0 }
        }
    };
    let count = match scenario.as_str() {
        "small" => 1000,
        "large" | "edit" => 2,
        "resume" => 1,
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
    let mut sink = None;
    if matches!(scenario.as_str(), "dual" | "slow") {
        first.set_storage_options(options)?;
        first.sync(&code, true, true).await?;
        registration = Some(first.serve());
        if scenario == "slow" {
            let addr = bn.bound();
            bn.stop().await?;
            // Linux 上 QUIC 后台任务可能在 stop 返回后才释放 UDP 端口。
            // 仅在准备阶段等待原端口，不更换已通告的地址。
            let stopped = Instant::now();
            sink = Some(loop {
                match std::net::UdpSocket::bind(addr) {
                    Ok(socket) => break socket,
                    Err(e)
                        if e.kind() == std::io::ErrorKind::AddrInUse
                            && stopped.elapsed().as_secs() < 5 =>
                    {
                        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
                    }
                    Err(e) => return Err(e.into()),
                }
            });
        }
    }
    if scenario == "edit" {
        second.sync(&code, true, true).await?;
        let path = src.join("00000.bin");
        let mut changed = fs::read(&path)?;
        changed[740_000] ^= 1;
        hashes[0] = blake3::hash(&changed);
        fs::write(path, changed)?;
        origin.scan_directory(true).await?;
    }
    if scenario == "resume" {
        let attempt = second.sync(&code, true, true);
        tokio::pin!(attempt);
        let state = dst.join(".RustSync/blocks.sqlite3");
        let wait = async {
            loop {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                if state.exists()
                    && let Ok(db) = rusqlite::Connection::open_with_flags(
                        &state,
                        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
                    )
                    && let Ok(count) = db.query_row("SELECT count(*) FROM incoming", [], |row| {
                        row.get::<_, i64>(0)
                    })
                    && count > 0
                {
                    eprintln!("RS_RESUME {count}");
                    break;
                }
            }
        };
        tokio::select! {
            _=&mut attempt=>anyhow::bail!("中断前已退出"),
            _=wait=>{}
        }
    }
    let sent_before = a.transfer_status().sent_bytes;
    let peer_before = b.transfer_status().sent_bytes;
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
    let mut physical = 0;
    for folder in ["blocks", "block-packs-v1"] {
        if let Ok(list) = fs::read_dir(dst.join(".RustSync").join(folder)) {
            for item in list {
                let entry = item?;
                physical += if entry.file_type()?.is_dir() {
                    fs::read_dir(entry.path())?.count()
                } else {
                    1
                };
            }
        }
    }
    eprintln!(
        "RS_BYTES {} {} {physical} {}",
        a.transfer_status().sent_bytes - sent_before,
        b.transfer_status().sent_bytes - peer_before,
        db.query_row("SELECT count(*) FROM blocks", [], |r| r.get::<_, i64>(0))?
    );
    if scenario == "dual" {
        let primary = a.transfer_status().sent_bytes - sent_before;
        let secondary = b.transfer_status().sent_bytes - peer_before;
        ensure!(
            primary > 0 && secondary > 0,
            "dual lanes {primary} + {secondary}"
        );
        ensure!(primary + secondary == report.downloaded_bytes);
    }
    drop(sink);
    drop(registration);
    Ok(())
}
