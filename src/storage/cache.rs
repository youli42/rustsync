//! Staging and retirement of hash-addressed bodies shared by publication,
//! migration and layout conversion.
use std::{
    fs::{self, File},
    io::{self, Seek},
    path::Path,
};

use anyhow::{Context, Result, ensure};
use rusqlite::Connection;

use super::verified_cached_body;
use crate::{
    blocks,
    catalog::{self, Catalog, FileEntry},
};

/// A head must survive a read back from committed chunks before its source
/// can be retired. Callers control when to remove any working copy.
pub(crate) fn record_packed(
    state: &Path,
    db: &mut Connection,
    entry: &FileEntry,
    source: File,
    limit: u32,
) -> Result<()> {
    blocks::record(db, entry, source, limit)?;
    blocks::verify_packed_head(db, entry)?;
    retire(state, db, entry, true)
}

/// The caller has verified the working copy or archived the previous revision.
pub(crate) fn retire_plain(state: &Path, db: &Connection, entry: &FileEntry) -> Result<()> {
    retire(state, db, entry, false)
}

fn retire(state: &Path, db: &Connection, entry: &FileEntry, packed: bool) -> Result<()> {
    let cached = state.join("cache").join(&entry.hash);
    if !cached.try_exists()?
        || !cached.symlink_metadata()?.is_file()
        || cached.canonicalize()? != cached
        || blocks::needed_by_plain_history(db, &entry.hash)?
        || Catalog::open(state)?.cache_reserved(&entry.hash)?
        || (packed && verified_cached_body(&cached, entry)?.is_none())
    {
        return Ok(());
    }
    // Another path sharing this hash may still need migration, even if
    // this path has already been converted to blocks.
    let mut stmt = db.prepare_cached(
        "SELECT path FROM versions JOIN plain_versions ON version=id
         WHERE current=1 AND name IS NULL AND hash=?1 AND path<>?2",
    )?;
    for other in stmt.query_map(rusqlite::params![entry.hash, entry.path], |row| {
        row.get::<_, String>(0)
    })? {
        if catalog::working_body(state, &other?, &entry.hash, entry.size)?.is_none() {
            return Ok(());
        }
    }
    if let Err(error) = fs::remove_file(cached)
        && error.kind() != io::ErrorKind::NotFound
    {
        eprintln!("缓存将在下次扫描重试清理: {error}");
    }
    Ok(())
}

pub(crate) fn ensure_body(state: &Path, entry: &FileEntry, mut file: File) -> Result<()> {
    let cache = state.join("cache");
    fs::create_dir_all(&cache)?;
    ensure!(cache.canonicalize()? == cache, "缓存目录路径异常");
    let target = cache.join(&entry.hash);
    if target.try_exists()? {
        ensure!(
            target.canonicalize()? == target && target.symlink_metadata()?.is_file(),
            "缓存路径异常"
        );
        if verified_cached_body(&target, entry)?.is_some() {
            return Ok(());
        }
    }
    let mut temp = tempfile::NamedTempFile::new_in(cache)?;
    file.rewind()?;
    blocks::copy_checked(file, temp.as_file_mut(), &entry.hash, entry.size)
        .context("文件在重建期间发生变化")?;
    temp.as_file().sync_all()?;
    temp.persist(target)?;
    Ok(())
}
