//! Read local revisions without checking them out or recalling online files.
use super::*;
use std::path::PathBuf;

const MAX_TEXT: u64 = 5 * 1024 * 1024;

fn database(directory: &Path) -> Result<Option<Connection>> {
    let state = folder::metadata_directory(directory)?;
    let path = state.join("blocks.sqlite3");
    if !path.try_exists()? {
        return Ok(None);
    }
    ensure!(
        path.symlink_metadata()?.is_file() && path.canonicalize()? == path,
        "版本库路径无效"
    );
    let db = Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    db.busy_timeout(Duration::from_secs(3))?;
    check_format(&db)?;
    Ok(Some(db))
}

/// A deleted file can be reached through an old revision in the repository list.
/// A legacy revision with no provable lineage stays isolated.
pub fn timeline(directory: &Path, path: &str, anchor: Option<i64>) -> Result<Vec<Version>> {
    catalog::validate_path(path)?;
    let Some(db) = database(directory)? else {
        return Ok(vec![]);
    };
    let detached = if anchor.is_none() && db.table_exists(None, "online_family")? {
        online::family(&db, path)?
    } else {
        None
    };
    let mut query = db.prepare(
        "WITH origin AS (
            SELECT id, family FROM versions LEFT JOIN version_family ON version=id
            WHERE path=?1 AND ((?2 IS NULL AND current=1) OR id=?2)
         )
         SELECT id,path,hash,size,recorded,current FROM versions
         WHERE path=?1 AND (id=(SELECT id FROM origin) OR id IN
           (SELECT version FROM version_family WHERE family=COALESCE((SELECT family FROM origin),?3)))
         ORDER BY current DESC,id DESC LIMIT 1001",
    )?;
    let rows = query
        .query_map(params![path, anchor, detached], read_version_row)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    ensure!(
        anchor.is_none() || !rows.is_empty(),
        "版本已清理或文件已改名，请刷新"
    );
    Ok(rows)
}

#[derive(Serialize, Debug)]
pub struct Document {
    pub text: Option<String>,
    pub reason: Option<&'static str>,
    pub working: bool,
    pub size: u64,
    pub hash: Option<String>,
}

fn checked_row(db: &Connection, path: &str, id: i64) -> Result<Version> {
    catalog::validate_path(path)?;
    let row = db
        .query_row(
            "SELECT id,path,hash,size,recorded,current FROM versions WHERE id=?1 AND path=?2",
            params![id, path],
            read_version_row,
        )
        .context("文件已改名或版本已清理，请刷新")?;
    catalog::validate_hash(&row.hash)?;
    ensure!(row.size >= 0, "文件长度无效");
    Ok(row)
}

// The current file on disk may be newer than its last indexed revision.
// Never use an unrelated working file for a deleted or retired revision.
fn working_file(directory: &Path, path: &str) -> Result<Option<File>> {
    let root = Dir::open_ambient_dir(directory, ambient_authority())?;
    let meta = match root.symlink_metadata(path) {
        Ok(meta) => meta,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    #[cfg(windows)]
    {
        use cap_std::fs::MetadataExt;
        use windows_sys::Win32::Storage::FileSystem::*;
        let recall = FILE_ATTRIBUTE_OFFLINE
            | FILE_ATTRIBUTE_RECALL_ON_OPEN
            | FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS;
        if meta.file_attributes() & recall != 0 {
            return Ok(None);
        }
    }
    ensure!(
        meta.is_file() && root.canonicalize(path)? == Path::new(path),
        "工作文件路径已变化"
    );
    Ok(Some(root.open(path)?.into_std()))
}

pub fn document(directory: &Path, path: &str, id: i64, working: bool) -> Result<Document> {
    let mut db = database(directory)?.context("版本库不存在")?;
    let tx = db.transaction()?;
    let row = checked_row(&tx, path, id)?;
    ensure!(!working || row.current, "当前版本已更新，请刷新");
    let file = if working {
        working_file(directory, path)?
    } else {
        None
    };
    let size = match &file {
        Some(f) => f.metadata()?.len(),
        None => row.size as u64,
    };
    let mut result = Document {
        text: None,
        reason: None,
        working: file.is_some(),
        size,
        hash: if file.is_none() { Some(row.hash) } else { None },
    };
    if size > MAX_TEXT {
        result.reason = Some("超过 5 MiB，未读取正文");
        return Ok(result);
    }
    let mut bytes = Vec::with_capacity(size as usize);
    if let Some(file) = file {
        file.take(size + 1).read_to_end(&mut bytes)?;
        ensure!(bytes.len() as u64 == size, "文件读取期间发生变化，请刷新");
        result.hash = Some(blake3::hash(&bytes).to_hex().to_string());
    } else {
        // Also bound writes if a damaged archive is larger than its declared size.
        bytes.resize(size as usize, 0);
        read_version(&tx, id, bytes.as_mut_slice())?;
    }
    match String::from_utf8(bytes) {
        Ok(s) if !s.chars().any(|c| c.is_control() && !c.is_whitespace()) => result.text = Some(s),
        _ => result.reason = Some("二进制文件或非 UTF-8 文本，无法逐行比较"),
    }
    Ok(result)
}

pub fn export_version(
    directory: &Path,
    path: &str,
    id: i64,
    destination: &Path,
) -> Result<PathBuf> {
    let destination = crate::snapshots::export_directory(destination)?;
    let mut db = database(directory)?.context("版本库不存在")?;
    let tx = db.transaction()?;
    checked_row(&tx, path, id)?;
    let name = Path::new(path).file_name().context("文件名无效")?;
    let target = destination.join(name);
    let mut temp = tempfile::NamedTempFile::new_in(&destination)?;
    read_version(&tx, id, temp.as_file_mut())?;
    temp.as_file().sync_all()?;
    temp.persist_noclobber(&target)
        .context("导出失败，请检查权限或选择没有同名文件的目录")?;
    Ok(target)
}
