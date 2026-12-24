//! 用同一个文件分别生成两个版本的测试程序，在本机回环网络双向验证。
//! 将 RUSTSYNC_COMPAT_TEST 指向另一版测试程序，单独运行 mixed_versions。
use anyhow::{Context, Result, ensure};
use rustsync::{FolderReplica, Receiver, ShareCodeKind, StorageKind, blocks};
use std::{fs, path::Path, process::Command, time::Duration};

async fn member(root: &Path, host: bool) -> Result<()> {
    let receiver = Receiver::open(&root.join(if host { "a" } else { "b" }))?;
    let _node = receiver.start_peer("127.0.0.1:0".parse()?).await?;
    let dir = root.join(if host { "src" } else { "dst" });
    fs::create_dir(&dir)?;
    let code = root.join("invitation");
    let done = root.join("complete");
    let sizes = [32768, 131072, 300000, 1700000];
    let mut hashes = Vec::new();
    for n in sizes {
        let mut data = vec![0; n];
        blake3::Hasher::new().finalize_xof().fill(&mut data);
        hashes.push(blake3::hash(&data).to_string());
        if host {
            fs::write(dir.join(n.to_string()), data)?;
        }
    }
    if host {
        let origin = receiver.host_folder(&dir).await?;
        let invite = origin.share_code(ShareCodeKind::Permanent).await?;
        let temp = root.join("pending");
        fs::write(&temp, invite)?;
        fs::rename(temp, code)?;
        while !done.exists() {
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
    } else {
        while !code.exists() {
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
        let replica = FolderReplica::open(&receiver, &dir)?;
        replica.rebuild_storage(StorageKind::Blocks)?;
        let report = replica.sync(&fs::read_to_string(code)?, true, true).await?;
        ensure!(report.files == sizes.len());
        ensure!(blocks::verify(&dir)?.damaged == 0);
        let versions = blocks::inspect(&dir)?.versions;
        for (size, hash) in sizes.into_iter().zip(hashes) {
            ensure!(
                versions
                    .iter()
                    .any(|v| v.current && v.path == size.to_string() && v.hash == hash)
            );
        }
        fs::write(done, b"ok")?;
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "需要两个版本的测试程序"]
async fn mixed_versions() -> Result<()> {
    if let Some(path) = std::env::var_os("RUSTSYNC_COMPAT_TEMP") {
        let host = std::env::var("RUSTSYNC_COMPAT_ROLE")? == "host";
        return tokio::time::timeout(Duration::from_secs(90), member(Path::new(&path), host))
            .await?;
    }
    let other = std::env::var_os("RUSTSYNC_COMPAT_TEST").context("缺少另一版本的测试程序")?;
    for host in [true, false] {
        let temp = tempfile::tempdir()?;
        let mut peer = Command::new(&other)
            .args(["--ignored", "--exact", "mixed_versions", "--nocapture"])
            .env("RUSTSYNC_COMPAT_TEMP", temp.path())
            .env("RUSTSYNC_COMPAT_ROLE", if host { "client" } else { "host" })
            .spawn()?;
        let result = tokio::time::timeout(Duration::from_secs(90), member(temp.path(), host)).await;
        if !matches!(result, Ok(Ok(()))) {
            let _ = peer.kill();
        }
        let status = peer.wait()?;
        result??;
        ensure!(status.success(), "另一版本未通过测试");
        eprintln!("mixed host={host} verified=4");
    }
    Ok(())
}
