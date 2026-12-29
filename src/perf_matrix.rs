use crate::{Catalog, FolderReplica, Receiver, ShareCodeKind, StorageKind, StorageOptions, blocks};
use anyhow::{Result, ensure};
use std::{
    fs,
    path::Path,
    thread,
    time::{Duration, Instant, SystemTime},
};

fn sample(group: &str, i: usize) -> Vec<u8> {
    let n = match group {
        "small" => 96 * 1024,
        "mixed" if i == 0 => 220 * 1024,
        "mixed" if i == 1 => 988 * 1024,
        "mixed" => {
            let d = i / 2 * 137 % 291;
            (if i.is_multiple_of(2) {
                511 - d
            } else {
                511 + d
            }) * 1024
                + if i == 57 { 15729 } else { 0 }
        }
        "audio" => 960_000,
        "video" => 640 * 360 * 3 / 2 * 36,
        _ => 600 * 1024,
    };
    let mut data = vec![0; n];
    blake3::Hasher::new()
        .update(&(i as u64).to_le_bytes())
        .finalize_xof()
        .fill(&mut data);
    if group == "audio" {
        // Ten seconds of deterministic mono PCM noise at 48 kHz.
        let mut wav = b"RIFF".to_vec();
        wav.extend((n as u32 + 36).to_le_bytes());
        wav.extend(b"WAVEfmt \x10\0\0\0\x01\0\x01\0\x80\xbb\0\0\0\x77\x01\0\x02\0\x10\0data");
        wav.extend((n as u32).to_le_bytes());
        wav.extend(data);
        return wav;
    }
    if group == "video" {
        let mut y = b"YUV4MPEG2 W640 H360 F24:1 Ip A1:1 C420jpeg\n".to_vec();
        for frame in data.as_chunks::<{ 640 * 360 * 3 / 2 }>().0 {
            y.extend(b"FRAME\n");
            y.extend(frame);
        }
        return y;
    }
    data
}

fn check(dst: &Path, hashes: &[blake3::Hash]) -> Result<(i64, i64)> {
    let report = blocks::verify(dst)?;
    ensure!(report.damaged == 0 && report.orphan_blocks == 0);
    let db = rusqlite::Connection::open(dst.join(".RustSync/blocks.sqlite3"))?;
    for (i, h) in hashes.iter().enumerate() {
        let actual: String = db.query_row(
            "SELECT hash FROM versions WHERE current=1 AND path=?1",
            [format!("{i:05}.bin")],
            |r| r.get(0),
        )?;
        ensure!(actual == h.to_string());
    }
    Ok(db.query_row("SELECT (SELECT count(*) FROM parts),page_count*page_size/1024 FROM pragma_page_count,pragma_page_size",[],|r|Ok((r.get(0)?,r.get(1)?)))?)
}

// A sync can finish a competing sweep while the benchmark is rescanning.
static OBSERVED: std::sync::Mutex<Option<(std::path::PathBuf, u64)>> = std::sync::Mutex::new(None);

pub(crate) fn record_sweep(key: &Path, bytes: u64) {
    if let Some((state, total)) = OBSERVED.lock().unwrap().as_mut()
        && state == key
    {
        *total += bytes;
    }
}

fn concurrent_gc(state: &Path) -> Result<thread::JoinHandle<Result<()>>> {
    let state = state.to_owned();
    let cache = state.join("cache");
    fs::create_dir_all(&cache)?;
    let mut paths = Vec::new();
    for i in 0..1024u32 {
        let bytes = i.to_le_bytes();
        let p = cache.join(blake3::hash(&bytes).to_string());
        let f = fs::File::create_new(&p)?;
        std::io::Write::write_all(&mut &f, &bytes)?;
        f.set_modified(SystemTime::now() - Duration::from_secs(1800))?;
        paths.push(p);
    }
    *OBSERVED.lock().unwrap() = Some((state.canonicalize()?, 0));
    let mut cat = Catalog::open(&state)?;
    let db = rusqlite::Connection::open(state.join("index.sqlite3"))?;
    let (tx, rx) = std::sync::mpsc::channel();
    let probe = thread::spawn(move || -> Result<Vec<u128>> {
        let mut waits = vec![];
        loop {
            let start = Instant::now();
            db.execute_batch("BEGIN IMMEDIATE")?;
            waits.push(start.elapsed().as_micros());
            db.execute_batch("ROLLBACK")?;
            if rx.recv_timeout(Duration::from_millis(5))
                != Err(std::sync::mpsc::RecvTimeoutError::Timeout)
            {
                return Ok(waits);
            }
        }
    });
    Ok(thread::spawn(move || {
        let start = Instant::now();
        let mut freed = cat.collect_garbage(&state)?;
        let first = start.elapsed().as_micros();
        let remaining = || -> Result<usize> {
            let mut n = 0;
            for p in &paths {
                n += usize::from(p.try_exists()?);
            }
            Ok(n)
        };
        let left = remaining()?;
        let mut retries = 0;
        while remaining()? > 0 {
            retries += 1;
            ensure!(retries <= 20);
            freed += cat.collect_garbage(&state)?;
        }
        // A concurrent collector can finish detaching before it commits.
        // Include its post-commit cleanup in the measured interval too.
        let expected = paths.len() as u64 * 4;
        let deadline = Instant::now() + Duration::from_secs(5);
        let total = loop {
            let bytes = OBSERVED.lock().unwrap().as_ref().unwrap().1;
            if bytes >= expected {
                break bytes;
            }
            ensure!(
                Instant::now() < deadline,
                "only {bytes} of {expected} bytes reclaimed"
            );
            thread::sleep(Duration::from_millis(1));
        };
        ensure!(total == expected);
        let full = start.elapsed().as_micros();
        tx.send(())?;
        let mut waits = probe.join().unwrap()?;
        // A successful sweep must also finish deletion outside the locks.
        for entry in fs::read_dir(&cache)? {
            let entry = entry?;
            ensure!(
                !entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with(".rustsync-gc-"),
                "detached garbage remains in {}",
                entry.path().display()
            );
        }
        eprintln!(
            "SWEEP_CHECK candidates={} remaining={} staged=0 samples={}",
            paths.len(),
            remaining()?,
            waits.len()
        );
        eprintln!("SWEEP_RAW_US {waits:?}");
        eprintln!("SWEEP_FREED bytes={total} foreground={freed}");
        ensure!(remaining()? == 0);
        waits.sort_unstable();
        eprintln!(
            "SWEEP {first} {full} {left} {retries} {} {}",
            waits[waits.len() * 95 / 100],
            waits.last().unwrap()
        );
        Ok(())
    }))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "isolated loopback benchmark"]
async fn matrix() -> Result<()> {
    let group = std::env::var("RS_GROUP")?;
    let tmp = tempfile::tempdir()?;
    let [src, dst, out] = ["src", "dst", "out"].map(|p| tmp.path().join(p));
    for p in [&src, &dst, &out] {
        fs::create_dir(p)?;
    }
    let count = match group.as_str() {
        "small" => 8,
        "mixed" => 58,
        "video" | "audio" => 1,
        _ => 4,
    };
    let mut hashes = vec![];
    let mut total = 0;
    for i in 0..count {
        let body = sample(&group, i);
        total += body.len();
        hashes.push(blake3::hash(&body));
        fs::write(src.join(format!("{i:05}.bin")), body)?;
    }
    let a = Receiver::open(&tmp.path().join("a"))?;
    let b = Receiver::open(&tmp.path().join("b"))?;
    let bind = "127.0.0.1:0".parse()?;
    let _an = a.start_peer(bind).await?;
    let _bn = b.start_peer(bind).await?;
    let origin = a.host_folder(&src).await?;
    origin.set_storage_options(StorageOptions {
        block_store: true,
        history_limit: 3,
        ..Default::default()
    })?;
    let code = origin.share_code(ShareCodeKind::Permanent).await?;
    let peer = FolderReplica::open(&b, &dst)?;
    peer.rebuild_storage(StorageKind::Blocks)?;
    let gc = matches!(group.as_str(), "gc" | "slow")
        .then(|| concurrent_gc(&dst.join(".RustSync")))
        .transpose()?;
    let now = Instant::now();
    let report = peer.sync(&code, true, true).await?;
    let first = now.elapsed().as_micros();
    if let Some(worker) = gc {
        worker.join().unwrap()?;
    }
    ensure!(report.files == count && report.downloaded_bytes == total as u64);
    let (parts, kib) = check(&dst, &hashes)?;
    let old = blocks::timeline(&dst, "00000.bin", None)?[0].id;
    let original = hashes[0];
    for (i, h) in hashes.iter_mut().enumerate() {
        let path = src.join(format!("{i:05}.bin"));
        let mut data = fs::read(&path)?;
        let start = if group == "video" {
            4096
        } else {
            data.len() / 3
        };
        for b in &mut data[start..start + 4096] {
            *b ^= 1;
        }
        *h = blake3::hash(&data);
        fs::write(path, data)?;
    }
    origin.scan_directory(true).await?;
    let now = Instant::now();
    let edit = peer.sync(&code, true, true).await?;
    let delta = now.elapsed().as_micros();
    let (_, after) = check(&dst, &hashes)?;
    let file = blocks::export_version(&dst, "00000.bin", old, &out)?;
    ensure!(blake3::hash(&fs::read(file)?) == original);
    eprintln!(
        "RESULT {group} {total} {parts} {kib} {after} {first} {delta} {}",
        edit.downloaded_bytes
    );
    if group == "medium" && std::env::var_os("RS_KEEP").is_some() {
        eprintln!("FIXTURE {}", tmp.keep().display());
    }
    Ok(())
}
#[test]
#[ignore = "read a previous matrix run"]
fn previous_layout() -> Result<()> {
    let dst = std::path::PathBuf::from(std::env::var("RS_PREVIOUS")?).join("dst");
    let out = tempfile::tempdir()?;
    let mut hashes = vec![];
    for i in 0..4 {
        let name = format!("{i:05}.bin");
        let versions = blocks::timeline(&dst, &name, None)?;
        ensure!(versions.len() == 2);
        let path = blocks::export_version(&dst, &name, versions[1].id, out.path())?;
        let mut body = sample("medium", i);
        ensure!(fs::read(path)? == body);
        for b in &mut body[204800..208896] {
            *b ^= 1;
        }
        hashes.push(blake3::hash(&body));
    }
    check(&dst, &hashes)?;
    Ok(())
}

#[test]
#[ignore = "compare repeatable edit positions without network or SQLite"]
fn edit_offsets() {
    for (group, count) in [("mixed", 58), ("medium", 4), ("audio", 1)] {
        for (min, avg, max) in [(40, 64, 128), (32, 80, 128), (40, 76, 104)] {
            let plan = |data: &[u8]| {
                fastcdc::v2020::StreamCDC::new(data, min * 1024, avg * 1024, max * 1024)
                    .map(|part| {
                        let data = part.unwrap().data;
                        (blake3::hash(&data), data.len())
                    })
                    .collect::<Vec<_>>()
            };
            let mut refs = 0;
            let mut delta = [0; 5];
            for i in 0..count {
                let mut data = sample(group, i);
                let before = plan(&data);
                refs += before.len();
                let n = data.len();
                for (sum, offset) in
                    delta
                        .iter_mut()
                        .zip([n / 8, n / 3, n / 2, n * 2 / 3, n * 7 / 8])
                {
                    for b in &mut data[offset..offset + 4096] {
                        *b ^= 1;
                    }
                    *sum += plan(&data)
                        .iter()
                        .filter(|p| !before.contains(p))
                        .map(|p| p.1)
                        .sum::<usize>();
                    for b in &mut data[offset..offset + 4096] {
                        *b ^= 1;
                    }
                }
            }
            eprintln!("{group} {min}/{avg}/{max} {refs} {delta:?}");
        }
    }
}
