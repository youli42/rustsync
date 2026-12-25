//! Persist the signed identity before recording release in the catalog.
//! Replay only the exact head whose release committed.
use super::*;
use catalog::Catalog;

pub(super) fn has_link(db: &Connection, path: &str) -> Result<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM online_family WHERE path=?1)",
        [path],
        |r| r.get(0),
    )?)
}

pub(super) fn family(db: &Connection, path: &str) -> Result<Option<i64>> {
    let Some((identity, family)) = db
        .query_row(
            "SELECT identity,family FROM online_family WHERE path=?1",
            [path],
            |r| Ok((r.get::<_, Vec<u8>>(0)?, r.get::<_, i64>(1)?)),
        )
        .optional()?
    else {
        return Ok(None);
    };
    let index = Connection::open_with_flags(
        plain::state(db)?.join("index.sqlite3"),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )?;
    let view = Catalog::read_view(&index)?;
    Ok(view
        .pending
        .get(path)
        .filter(|c| c.file.is_some() && c.identity().as_slice() == identity)
        .map(|_| family))
}

pub(crate) fn prepare(state: &Path, cat: &Catalog, entries: &[FileEntry]) -> Result<()> {
    if !state.join("blocks.sqlite3").is_file() {
        return Ok(());
    }
    let view = cat.member_view()?;
    let mut db = open(state)?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    for entry in entries {
        if let Some(change) = view
            .pending
            .get(&entry.path)
            .filter(|c| c.file.as_ref().is_some_and(|f| f.hash == entry.hash))
        {
            tx.execute(
                "INSERT OR REPLACE INTO online_family(path,identity,family,pending,hash)
             SELECT path,?1,family,id,hash FROM versions JOIN version_family ON version=id
             WHERE path=?2 AND current=1 AND hash=?3",
                params![change.identity().as_slice(), entry.path, entry.hash],
            )?;
        }
    }
    tx.commit()?;
    Ok(())
}

pub(crate) fn recover(state: &Path, cat: &Catalog) -> Result<()> {
    if !state.join("blocks.sqlite3").is_file() {
        return Ok(());
    }
    let mut db = open(state)?;
    let pending = db
        .prepare("SELECT path,hash,pending FROM online_family WHERE pending IS NOT NULL")?
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    if pending.is_empty() {
        return Ok(());
    }
    let mut changed = false;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    for (path, hash, id) in pending {
        if cat.release_recorded(&path, &hash)? {
            changed |= tx.execute(
                "DELETE FROM versions WHERE id=?1 AND path=?2 AND hash=?3 AND current=1
              AND NOT EXISTS(SELECT 1 FROM plain_versions WHERE version=?1 AND name IS NOT NULL)",
                params![id, path, hash],
            )? > 0;
            tx.execute(
                "UPDATE online_family SET pending=NULL WHERE pending=?1",
                [id],
            )?;
        } else {
            tx.execute("DELETE FROM online_family WHERE pending=?1", [id])?;
        }
    }
    if changed {
        gc(&tx)?;
    }
    tx.commit()?;
    Ok(())
}
