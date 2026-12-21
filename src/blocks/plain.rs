//! Ordinary file heads refer to the working tree. A named archive is created
//! only on retirement. Older installations may still have hash-addressed bodies.
use super::*;
use chrono::Local;
use std::{fs, io, path::PathBuf};
use tempfile::NamedTempFile;

pub(super) fn state(db: &Connection) -> Result<PathBuf> {
    Ok(Path::new(db.path().context("缺少版本库路径")?)
        .parent()
        .context("版本库路径无效")?
        .canonicalize()?)
}

pub(super) fn checked_dir(root: &Path, part: &str) -> Result<PathBuf> {
    let dir = root.join(part);
    if !dir.try_exists()? {
        fs::create_dir(&dir)?;
    }
    ensure!(
        dir.symlink_metadata()?.is_dir() && dir.canonicalize()? == dir,
        "存储目录已重定向"
    );
    Ok(dir)
}

fn checked_path(root: &Path, name: &str) -> Result<PathBuf> {
    catalog::validate_path(name)?;
    let path = root.join(name);
    ensure!(
        path.symlink_metadata()?.is_file() && path.canonicalize()? == path,
        "版本文件路径异常"
    );
    Ok(path)
}

pub(crate) fn copy_checked(
    mut file: File,
    mut dest: impl Write,
    hash: &str,
    size: u64,
) -> Result<()> {
    let mut h = blake3::Hasher::new();
    let mut buf = vec![0; 128 * 1024];
    let mut len = 0;
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
        dest.write_all(&buf[..n])?;
        len += n as u64;
    }
    ensure!(
        len == size && h.finalize().to_hex().as_str() == hash,
        "历史文件内容校验失败"
    );
    Ok(())
}

pub(super) fn read(
    db: &Connection,
    id: i64,
    hash: &str,
    size: u64,
    out: impl Write,
) -> Result<bool> {
    if !db.table_exists(None, "plain_versions")? {
        return Ok(false);
    }
    let Some(name) = db
        .query_row(
            "SELECT name FROM plain_versions WHERE version=?1",
            [id],
            |r| r.get::<_, Option<String>>(0),
        )
        .optional()?
    else {
        return Ok(false);
    };
    catalog::validate_hash(hash)?;
    let dir = state(db)?;
    let source = if let Some(name) = name {
        File::open(checked_path(&dir.join("history"), &name)?)?
    } else {
        let (path, current): (String, bool) =
            db.query_row("SELECT path,current FROM versions WHERE id=?1", [id], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })?;
        let live = if current {
            catalog::working_body(&dir, &path, hash, size)?
        } else {
            None
        };
        if let Some(file) = live {
            file
        } else {
            File::open(
                checked_path(&dir.join("cache"), hash)
                    .context("本机缺少此版本，需从其他设备恢复")?,
            )?
        }
    };
    copy_checked(source, out, hash, size)?;
    Ok(true)
}

pub(super) fn archive(db: &Connection, path: &str) -> Result<()> {
    let Some((id, hash, size)) = db
        .query_row(
            "SELECT id,hash,size FROM versions JOIN plain_versions ON version=id
        WHERE current=1 AND path=?1 AND name IS NULL",
            [path],
            |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, i64>(2)?,
                ))
            },
        )
        .optional()?
    else {
        return Ok(());
    };
    catalog::validate_hash(&hash)?;
    let root = state(db)?;
    let live = catalog::working_body(&root, path, &hash, size.try_into()?)?;
    if live.is_none() && !root.join("cache").join(&hash).try_exists()? {
        // An offline external overwrite can leave only revision metadata.
        eprintln!("「{path}」历史版本 #{id} 缺少正文，已保留版本记录");
        return Ok(());
    }
    write_archive(db, id, path, &hash, size, Local::now(), live)
}

// Apply a peer response only to the revision requested, never to a newer
// head. Identical bytes can also repair a missing, already retired revision.
pub(crate) fn recover_plain(
    db: &mut Connection,
    entry: &FileEntry,
    mut file: File,
    current: bool,
) -> Result<bool> {
    use std::io::Seek;
    if !current && !super::needed_by_plain_history(db, &entry.hash)? {
        return Ok(false);
    }
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let ids = tx
        .prepare(
            "SELECT id,path FROM versions JOIN plain_versions ON version=id
        WHERE hash=?1 AND size=?2 AND current=?3 AND name IS NULL AND (?3=0 OR path=?4)",
        )?
        .query_map(
            params![entry.hash, i64::try_from(entry.size)?, current, entry.path],
            |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)),
        )?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let recovered = !ids.is_empty();
    for (id, path) in ids {
        catalog::validate_path(&path)?;
        file.rewind()?;
        write_archive(
            &tx,
            id,
            &path,
            &entry.hash,
            entry.size.try_into()?,
            Local::now(),
            Some(file.try_clone()?),
        )?;
    }
    tx.commit()?;
    Ok(recovered)
}

fn write_archive(
    db: &Connection,
    id: i64,
    path: &str,
    hash: &str,
    size: i64,
    stamp: chrono::DateTime<Local>,
    source: Option<File>,
) -> Result<()> {
    let root = state(db)?;
    let history = checked_dir(&root, "history")?;
    let parent = checked_dir(&history, &id.to_string())?;
    let file = Path::new(path);
    let stem = file.file_stem().context("缺少文件名")?.to_string_lossy();
    let ext = file
        .extension()
        .map_or(String::new(), |s| format!(".{}", s.to_string_lossy()));
    let stamp = stamp.format("%Y%m%d_%H%M%S").to_string();
    let suffix = format!("_{stamp}{ext}");
    let mut base = String::new();
    for ch in stem.chars() {
        if base.encode_utf16().count() + ch.len_utf16() + suffix.encode_utf16().count() > 250
            || base.len() + ch.len_utf8() + suffix.len() > 250
        {
            break;
        }
        base.push(ch)
    }
    let name = format!("{base}{suffix}");
    let target = parent.join(&name);
    if target.try_exists()? {
        copy_checked(
            File::open(checked_path(&parent, &name)?)?,
            io::sink(),
            hash,
            size as u64,
        )?;
    } else {
        create_archive(&parent, &name, cfg!(target_os = "android"), |out| {
            if let Some(file) = source {
                copy_checked(file, out, hash, size.try_into()?)
            } else {
                read_version(db, id, out)
            }
        })?;
    }
    db.execute(
        "INSERT INTO plain_versions(version,name) VALUES(?1,?2)
         ON CONFLICT(version) DO UPDATE SET name=excluded.name",
        params![id, format!("{id}/{name}")],
    )?;
    Ok(())
}

fn create_archive(
    parent: &Path,
    name: &str,
    direct: bool,
    write: impl FnOnce(&mut File) -> Result<()>,
) -> Result<()> {
    // Android shared storage can deny both RENAME_NOREPLACE and hard links.
    // Reserve the exact name with create_new. The database only publishes
    // this revision after the verified write and sync succeed.
    let mut tmp = if direct {
        tempfile::Builder::new()
            .prefix(name)
            .rand_bytes(0)
            .tempfile_in(parent)?
    } else {
        NamedTempFile::new_in(parent)?
    };
    write(tmp.as_file_mut())?;
    tmp.as_file().sync_all()?;
    if direct {
        tmp.keep()?;
    } else {
        tmp.persist_noclobber(parent.join(name))?;
    }
    Ok(())
}

/// Each revision is independently restartable. The original remains readable
/// until the new representation passes verification and the transaction commits.
pub(crate) fn convert_history(db: &mut Connection, packed: bool) -> Result<()> {
    let root = state(db)?;
    let ids = db
        .prepare(
            "SELECT id FROM versions LEFT JOIN plain_versions ON version=id
         WHERE current=0 AND (version IS NOT NULL)=?1 ORDER BY id",
        )?
        .query_map([packed], |r| r.get::<_, i64>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let task = crate::index_task::Task::new(&root, "重建版本历史", ids.len());
    for id in ids {
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let (path, hash, size, stamp) = tx.query_row(
            "SELECT path,hash,size,coalesce(retired_ms,recorded)
             FROM versions LEFT JOIN history_since ON version=id WHERE id=?1 AND current=0",
            [id],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, i64>(2)?,
                    r.get::<_, i64>(3)?,
                ))
            },
        )?;
        catalog::validate_path(&path)?;
        catalog::validate_hash(&hash)?;
        if packed {
            let name: Option<String> = tx.query_row(
                "SELECT name FROM plain_versions WHERE version=?1",
                [id],
                |r| r.get(0),
            )?;
            // An offline overwrite may legitimately have only a version
            // identity. Preserve that record for later peer recovery.
            if name.is_none() && !root.join("cache").join(&hash).try_exists()? {
                task.advance(1);
                continue;
            }
            let src = match &name {
                Some(name) => checked_path(&root.join("history"), name)?,
                None => checked_path(&root.join("cache"), &hash)
                    .with_context(|| format!("「{path}」历史版本 #{id} 缺少正文"))?,
            };
            import(
                &tx,
                File::open(src)?,
                size.try_into()?,
                &hash,
                |seq, chunk, _| {
                    tx.execute(
                        "INSERT INTO parts VALUES(?1,?2,?3)",
                        params![id, seq, chunk],
                    )?;
                    Ok(())
                },
            )?;
            tx.execute("DELETE FROM plain_versions WHERE version=?1", [id])?;
            if let Some(name) = name {
                tx.execute(
                    "INSERT OR IGNORE INTO expired_plain VALUES(?1,?2)",
                    params![name, hash],
                )?;
            }
        } else {
            let stamp = chrono::DateTime::from_timestamp_millis(stamp)
                .context("版本时间超出范围")?
                .with_timezone(&Local);
            write_archive(&tx, id, &path, &hash, size, stamp, None)?;
            tx.execute("DELETE FROM range_index WHERE version=?1", [id])?;
            tx.execute("DELETE FROM parts WHERE version=?1", [id])?;
        }
        read_version(&tx, id, io::sink())?;
        tx.commit()?;
        task.advance(1);
    }
    if !packed {
        gc(db)?;
    }
    cleanup(db)
}

// Filesystem deletion happens only after the database commits. A crash leaves
// a retryable queue, never a live version whose payload has been unlinked.
pub(super) fn cleanup(db: &Connection) -> Result<()> {
    files::cleanup(db)?;
    let pending = db
        .prepare("SELECT name,hash FROM expired_plain")?
        .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    if pending.is_empty() {
        return Ok(());
    }
    let root = state(db)?.join("history");
    for (name, hash) in pending {
        if root.join(&name).try_exists()? {
            let path = checked_path(&root, &name)?;
            let mut h = blake3::Hasher::new();
            h.update_reader(File::open(&path)?)?;
            if h.finalize().to_hex().as_str() != hash {
                continue;
            }
            fs::remove_file(&path)?;
            if let Some(parent) = path.parent() {
                let _ = fs::remove_dir(parent);
            }
        }
        db.execute("DELETE FROM expired_plain WHERE name=?1", [name])?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shared_storage_archive_never_overwrites_an_existing_file() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let name = "资料 ①_20261215_212129.json";
        create_archive(dir.path(), name, true, |out| {
            out.write_all(b"original")?;
            Ok(())
        })?;
        let second = create_archive(dir.path(), name, true, |_| panic!("name already taken"));
        assert_eq!(
            second.unwrap_err().downcast::<io::Error>()?.kind(),
            io::ErrorKind::AlreadyExists
        );
        assert_eq!(fs::read(dir.path().join(name))?, b"original");
        Ok(())
    }

    #[test]
    fn shared_storage_archive_removes_partial_file_before_retry() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let name = "old.txt";
        let failed = create_archive(dir.path(), name, true, |out| {
            out.write_all(b"partial")?;
            anyhow::bail!("simulated integrity failure")
        });
        assert!(failed.is_err());
        assert!(!dir.path().join(name).try_exists()?);
        create_archive(dir.path(), name, true, |out| {
            out.write_all(b"complete")?;
            Ok(())
        })?;
        assert_eq!(fs::read(dir.path().join(name))?, b"complete");
        Ok(())
    }
}
