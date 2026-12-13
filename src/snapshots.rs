//! Local immutable file manifests, shared between pinned snapshots and trash.
//! Objects and working versions use the same block table, with independent lifetimes.
use crate::{blocks, catalog, folder, storage};
use anyhow::{Context, Result, ensure};
use cap_std::{ambient_authority, fs::Dir};
use rusqlite::{Connection, TransactionBehavior, params};
use serde::Serialize;
use std::{
    collections::BTreeMap,
    io::{self, Write},
    path::Path,
};

#[derive(Serialize, Debug)]
pub struct Snapshot {
    pub id: i64,
    pub created_ms: i64,
    pub trash: bool,
    pub digest: String,
    pub files: i64,
    pub bytes: i64,
    pub first_path: String,
}

#[derive(Serialize, Debug)]
pub struct Page {
    pub items: Vec<Snapshot>,
    pub next_before: Option<i64>,
}

type Manifest = BTreeMap<String, (String, i64)>;

fn digest(files: &Manifest) -> Result<String> {
    let mut h = blake3::Hasher::new_derive_key("RustSync local file manifest v1");
    serde_json::to_writer(&mut h, files)?;
    Ok(h.finalize().to_hex().to_string())
}

fn manifest(db: &Connection, id: i64) -> Result<Manifest> {
    let expected: String = db
        .query_row("SELECT digest FROM snapshots WHERE id=?1", [id], |r| {
            r.get(0)
        })
        .context("找不到该记录")?;
    let files:Manifest=db.prepare("SELECT path,object,size FROM snapshot_entries JOIN objects ON object=objects.hash WHERE snapshot=?1")?
        .query_map([id],|r|Ok((r.get(0)?,(r.get(1)?,r.get(2)?))))?.collect::<rusqlite::Result<_>>()?;
    ensure!(
        !files.is_empty() && digest(&files)? == expected,
        "快照清单校验失败"
    );
    for path in files.keys() {
        catalog::validate_path(path)?;
    }
    Ok(files)
}

fn read_object(db: &Connection, hash: &str, size: i64, out: impl Write) -> Result<()> {
    let mut stmt=db.prepare("SELECT chunk,data,seq FROM object_parts LEFT JOIN blocks ON chunk=blocks.hash WHERE object=?1 ORDER BY seq")?;
    blocks::read_parts(stmt.query([hash])?, hash, size, out)
}

pub(crate) fn verify(db: &Connection, report: &mut blocks::IntegrityReport) -> Result<()> {
    let mut issue = |error: anyhow::Error| {
        report.damaged += 1;
        if report.issues.len() < 20 {
            report.issues.push(format!("{error:#}"));
        }
    };
    let mut query = db.prepare("SELECT id FROM snapshots")?;
    for id in query.query_map([], |r| r.get::<_, i64>(0))? {
        let id = id?;
        if let Err(e) = manifest(db, id) {
            issue(e.context(format!("快照 #{id}")));
        }
    }
    let mut query = db.prepare("SELECT hash,size FROM objects")?;
    for row in query.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get(1)?)))? {
        let (hash, size) = row?;
        report.objects += 1;
        if let Err(e) = read_object(db, &hash, size, io::sink()) {
            issue(e.context(format!("快照文件 {hash}")));
        }
    }
    Ok(())
}

// A backup must fail visibly on unreadable files. The regular sync scanner
// intentionally tolerates transient errors, so it is unsuitable here.
fn scan(dir: &Dir, prefix: &str, files: &mut Manifest) -> Result<()> {
    for item in dir.entries()? {
        let item = item?;
        let name = item.file_name();
        let name = name.to_str().context("文件名无法用 UTF-8 表示")?;
        if name.eq_ignore_ascii_case(".RustSync") {
            continue;
        }
        let path = format!("{prefix}{name}");
        catalog::validate_path(&path)?;
        let kind = item.file_type()?;
        if kind.is_dir() {
            scan(&dir.open_dir(name)?, &format!("{path}/"), files)?;
        } else if kind.is_file() {
            let hash = folder::hash_file(dir, name)?.context("快照期间文件被移动")?;
            files.insert(path, (hash, i64::try_from(dir.metadata(name)?.len())?));
        } else {
            anyhow::bail!("无法为链接或特殊文件创建快照：{path}");
        }
    }
    Ok(())
}

fn save(state: &Path, root: &Dir, files: Manifest, trash: bool) -> Result<i64> {
    ensure!(!files.is_empty(), "本机目录没有可保存的文件");
    let mut db = blocks::open(state)?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    tx.execute(
        "INSERT INTO snapshots(created,trash,digest) VALUES(?1,?2,?3)",
        params![i64::try_from(storage::now())?, trash, digest(&files)?],
    )?;
    let id = tx.last_insert_rowid();
    let mut checked = std::collections::BTreeSet::new();
    for (path, (hash, size)) in &files {
        catalog::validate_path(path)?;
        ensure!(
            root.canonicalize(path)? == Path::new(path) && root.symlink_metadata(path)?.is_file(),
            "文件路径发生变化"
        );
        if checked.insert(hash) {
            let new = tx.execute(
                "INSERT INTO objects(hash,size) VALUES(?1,?2) ON CONFLICT(hash) DO NOTHING",
                params![hash, size],
            )?;
            if new == 1 {
                blocks::import(
                    &tx,
                    root.open(path)?.into_std(),
                    u64::try_from(*size)?,
                    hash,
                    |seq, chunk| {
                        tx.execute(
                            "INSERT INTO object_parts VALUES(?1,?2,?3)",
                            params![hash, seq, chunk],
                        )?;
                        Ok(())
                    },
                )?;
            } else {
                read_object(&tx, hash, *size, io::sink())?;
            }
        }
        tx.execute(
            "INSERT INTO snapshot_entries VALUES(?1,?2,?3)",
            params![id, path, hash],
        )?;
    }
    ensure!(manifest(&tx, id)? == files, "快照写入不完整");
    if !trash {
        let mut check = Manifest::new();
        scan(root, "", &mut check)?;
        ensure!(check == files, "保存期间目录发生变化，请重试");
    }
    tx.commit()?;
    Ok(id)
}

/// Captures only regular files present on this device. No network reads.
pub fn create(directory: &Path) -> Result<i64> {
    let state = folder::metadata_directory(directory)?;
    let root = Dir::open_ambient_dir(directory, ambient_authority())?;
    let mut files = Manifest::new();
    scan(&root, "", &mut files)?;
    save(&state, &root, files, false)
}

pub(crate) fn recycle(state: &Path, root: &Dir, path: &str, expected: &str) -> Result<()> {
    let size = i64::try_from(root.symlink_metadata(path)?.len())?;
    let files = Manifest::from([(path.to_owned(), (expected.to_owned(), size))]);
    save(state, root, files, true)?;
    // Detach first so an editor replacing the original path after verification
    // cannot cause the replacement to be unlinked. Never auto-delete this slot.
    let slot = tempfile::Builder::new()
        .prefix("pending-delete-")
        .tempdir_in(state)?
        .keep();
    let relative = Path::new(".RustSync")
        .join(slot.file_name().context("暂存路径无效")?)
        .join("original");
    if let Err(error) = root.rename(path, root, &relative) {
        let _ = std::fs::remove_dir(&slot);
        return Err(error.into());
    }
    let detached = Dir::open_ambient_dir(&slot, ambient_authority())?;
    ensure!(
        folder::hash_file(&detached, "original")?.as_deref() == Some(expected),
        "文件在删除时发生变化，已保留在 {}",
        slot.display()
    );
    detached.remove_file("original")?;
    drop(detached);
    let _ = std::fs::remove_dir(slot);
    Ok(())
}

pub fn list(directory: &Path, trash: bool, before: Option<i64>) -> Result<Page> {
    let db = blocks::open(&folder::metadata_directory(directory)?)?;
    let mut items=db.prepare("SELECT s.id,created,trash,digest,count(e.path),coalesce(sum(o.size),0),coalesce(min(e.path),'')
        FROM snapshots s LEFT JOIN snapshot_entries e ON e.snapshot=s.id LEFT JOIN objects o ON o.hash=e.object
        WHERE trash=?1 AND s.id<?2 GROUP BY s.id ORDER BY s.id DESC LIMIT 51")?
        .query_map(params![trash,before.unwrap_or(i64::MAX)],|r|Ok(Snapshot{id:r.get(0)?,created_ms:r.get(1)?,trash:r.get(2)?,digest:r.get(3)?,files:r.get(4)?,bytes:r.get(5)?,first_path:r.get(6)?}))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let next_before = (items.len() > 50).then(|| items[49].id);
    items.truncate(50);
    Ok(Page { items, next_before })
}

pub fn remove(directory: &Path, id: i64) -> Result<()> {
    let mut db = blocks::open(&folder::metadata_directory(directory)?)?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    ensure!(
        tx.execute("DELETE FROM snapshots WHERE id=?1", [id])? == 1,
        "未找到快照或回收站记录"
    );
    blocks::gc(&tx)?;
    tx.commit()?;
    Ok(())
}

/// Publish a complete verified tree in one rename. Never replace a working file.
pub fn recover(directory: &Path, id: i64) -> Result<String> {
    recover_selection(directory, id, None)
}

pub fn recover_selection(directory: &Path, id: i64, selection: Option<&str>) -> Result<String> {
    let state = folder::metadata_directory(directory)?;
    materialize(&state, id, selection, &state, directory)
}

/// The caller selects a destination using a native picker. Reject all RustSync
/// trees, including nested paths reached through symlinks and inactive shares.
pub fn export(
    directory: &Path,
    id: i64,
    selection: Option<&str>,
    destination: &Path,
) -> Result<String> {
    let state = folder::metadata_directory(directory)?;
    let destination = destination.canonicalize()?;
    ensure!(destination.is_dir(), "请选择现有文件夹");
    for ancestor in destination.ancestors() {
        match ancestor.join(".RustSync").symlink_metadata() {
            Ok(_) => anyhow::bail!("请在 RustSync 共享目录之外选择导出位置"),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
    }
    materialize(&state, id, selection, &destination, &destination)
}

#[derive(Serialize, Debug)]
pub struct Entry {
    pub path: String,
    pub size: i64,
    pub hash: String,
}

pub fn entries(directory: &Path, id: i64, after: Option<&str>) -> Result<Vec<Entry>> {
    let mut db = blocks::open(&folder::metadata_directory(directory)?)?;
    let tx = db.transaction()?;
    // The composite primary key makes paging independent of the number of
    // earlier rows. Recovery still checks the complete manifest before writing.
    tx.query_row("SELECT 1 FROM snapshots WHERE id=?1", [id], |_| Ok(()))
        .context("找不到该快照")?;
    let rows = tx
        .prepare(
            "SELECT path,size,object FROM snapshot_entries JOIN objects ON object=objects.hash
         WHERE snapshot=?1 AND path>?2 ORDER BY path LIMIT 51",
        )?
        .query_map(params![id, after.unwrap_or("")], |r| {
            Ok(Entry {
                path: r.get(0)?,
                size: r.get(1)?,
                hash: r.get(2)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for entry in &rows {
        catalog::validate_path(&entry.path)?;
        catalog::validate_hash(&entry.hash)?;
        ensure!(entry.size >= 0, "快照文件大小无效");
    }
    Ok(rows)
}

fn materialize(
    state: &Path,
    id: i64,
    selection: Option<&str>,
    staging: &Path,
    destination: &Path,
) -> Result<String> {
    let mut db = blocks::open(state)?;
    let tx = db.transaction()?;
    let mut files = manifest(&tx, id)?;
    if let Some(path) = selection {
        let object = files.remove(path).context("所选文件不在此快照中")?;
        files = Manifest::from([(path.to_string(), object)]);
    }
    let temp = tempfile::Builder::new()
        .prefix("restore-")
        .tempdir_in(staging)?;
    let out = Dir::open_ambient_dir(temp.path(), ambient_authority())?;
    for (path, (hash, size)) in files {
        let path = Path::new(&path);
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            out.create_dir_all(parent)?;
        }
        let mut file = out.open_with(
            path,
            cap_std::fs::OpenOptions::new().create_new(true).write(true),
        )?;
        read_object(&tx, &hash, size, &mut file)?;
        file.sync_all()?;
    }
    drop(out);
    let name = format!(
        "Recovered-{id}-{}",
        temp.path().file_name().unwrap().to_string_lossy()
    );
    let target = destination.join(&name);
    ensure!(!target.try_exists()?, "恢复目录已存在");
    std::fs::rename(temp.path(), target)?;
    let _ = temp.keep();
    Ok(name)
}
