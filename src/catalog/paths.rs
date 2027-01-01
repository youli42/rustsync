//! RS3 has no publisher base. Each path has one signed winner and a clock
//! that may also include losing concurrent events. Persist both atomically.
use super::*;
use crate::changes::{Change, View};
use flate2::{Compression, read::ZlibDecoder, write::ZlibEncoder};
use std::io::Read;

// Old builds must fail closed instead of regarding a migrated replica as empty.
const FORMAT: &str = r#""rs3-paths-v1""#;

pub(super) fn normalized(db: &Connection) -> Result<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM member_view WHERE payload=?1)",
        [FORMAT],
        |r| r.get(0),
    )?)
}

pub(super) fn migrate(db: &mut Connection) -> Result<()> {
    let needs_migration = |db: &Connection| {
        db.query_row(
            "SELECT EXISTS(SELECT 1 FROM source CROSS JOIN member_view
         WHERE source.peer GLOB 'rs3-*' AND payload<>?1)",
            [FORMAT],
            |r| r.get::<_, bool>(0),
        )
    };
    if !needs_migration(db)? {
        return Ok(());
    }
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    if needs_migration(&tx)? {
        let old = Catalog::read_view(&tx)?;
        store(&tx, &old, None)?;
    }
    tx.commit()?;
    Ok(())
}

pub(super) fn read(db: &Connection) -> Result<View> {
    // read_view is also used on an existing transaction or read-only connection.
    let _snapshot = db
        .is_autocommit()
        .then(|| db.unchecked_transaction())
        .transpose()?;
    let payload: Option<String> = db
        .query_row("SELECT payload FROM member_view WHERE id=1", [], |r| {
            r.get(0)
        })
        .optional()?;
    match payload.as_deref() {
        None => Ok(View::default()),
        Some(FORMAT) => load(db, None),
        Some(old) => Ok(serde_json::from_str(old)?),
    }
}

pub(super) fn load(db: &Connection, paths: Option<&BTreeSet<String>>) -> Result<View> {
    let mut stmt = db.prepare(match paths {
        Some(_) => {
            "SELECT path,kind,event,seen FROM member_events
                     WHERE path IN (SELECT value FROM json_each(?1))"
        }
        None => "SELECT path,kind,event,seen FROM member_events ORDER BY path",
    })?;
    let mut rows = if let Some(paths) = paths {
        stmt.query([serde_json::to_string(paths)?])?
    } else {
        stmt.query([])?
    };
    let mut view = View::default();
    while let Some(row) = rows.next()? {
        let path: String = row.get(0)?;
        let kind: i32 = row.get(1)?;
        let bytes = row.get_ref(2)?.as_blob()?;
        let edit: Change = if kind == 0 {
            let mut json = Vec::new();
            ZlibDecoder::new(bytes)
                .take(1024 * 1024)
                .read_to_end(&mut json)?;
            serde_json::from_slice(&json)?
        } else {
            serde_json::from_slice(bytes)?
        };
        ensure!(
            edit.path == path && event_kind(&edit) == kind,
            "仓库路径索引不一致"
        );
        let clock = match row.get::<_, Option<Vec<u8>>>(3)? {
            Some(data) => serde_json::from_slice(&data)?,
            None => edit.clock.clone(),
        };
        view.seen.insert(path.clone(), clock);
        view.pending.insert(path, edit);
    }
    Ok(view)
}

impl Catalog {
    /// Local edits only need clocks and ancestry for their own paths.
    pub(crate) fn member_paths(&self, paths: &BTreeSet<String>) -> Result<View> {
        let tx = self.0.unchecked_transaction()?;
        if normalized(&tx)? {
            load(&tx, Some(paths))
        } else {
            read(&tx)
        }
    }
}

#[cfg(feature = "media-library")]
impl Catalog {
    /// A content hash cannot distinguish deletion followed by recreation.
    /// Return the exact signed head that guards resource_commit.
    pub(crate) fn signed_file(&self, path: &str) -> Result<Option<(String, FileEntry)>> {
        let mut stmt = self.0.prepare_cached(
            "SELECT kind,event FROM member_events
            WHERE path=?1 AND kind<>0",
        )?;
        let row = stmt
            .query_row([path], |r| {
                Ok((r.get::<_, i32>(0)?, r.get::<_, Vec<u8>>(1)?))
            })
            .optional()?;
        let Some((kind, raw)) = row else {
            let directory: bool = self.0.query_row(
                "SELECT EXISTS(SELECT 1 FROM member_events WHERE path>=?1 AND path<?2 AND kind<>0)",
                params![format!("{path}/"), format!("{path}0")],
                |r| r.get(0),
            )?;
            ensure!(!directory, "不能读取目录");
            return Ok(None);
        };
        ensure!(kind == 1, "不能读取目录");
        let edit: Change = serde_json::from_slice(&raw)?;
        let tag = blake3::Hash::from_bytes(edit.fingerprint()).to_string();
        let file = edit.file.context("缺少签名文件")?;
        ensure!(file.path == path && edit.path == path, "签名路径不一致");
        file.validate()?;
        Ok(Some((tag, file)))
    }
}

fn event_kind(edit: &Change) -> i32 {
    if edit.directory {
        2
    } else if edit.file.is_some() {
        1
    } else {
        0
    }
}

pub(super) fn store(db: &Connection, view: &View, paths: Option<&BTreeSet<String>>) -> Result<()> {
    if paths.is_none() {
        ensure!(
            view.pending.len() == view.seen.len() && !view.offline,
            "旧仓库缺少签名事件"
        );
        db.execute("DELETE FROM member_events", [])?;
        db.execute("INSERT OR REPLACE INTO member_view VALUES(1,?1)", [FORMAT])?;
    }
    let mut write = db.prepare(
        "INSERT INTO member_events(path,kind,event,seen) VALUES(?1,?2,?3,?4)
         ON CONFLICT(path) DO UPDATE SET kind=excluded.kind,event=excluded.event,seen=excluded.seen
         WHERE event<>excluded.event OR seen IS NOT excluded.seen",
    )?;
    let mut save = |path: &String| -> Result<()> {
        let edit = view.pending.get(path).context("缺少签名事件")?;
        let seen = view.seen.get(path).context("缺少版本向量")?;
        // Most heads have no losing branches. Do not duplicate their clock.
        let extra = (seen != &edit.clock)
            .then(|| serde_json::to_vec(seen))
            .transpose()?;
        let kind = event_kind(edit);
        // Never expire a tombstone on a timer. Keep its complete signed event
        // until a succeeding event replaces this row, including after restart.
        let data = if kind == 0 {
            let mut encoder = ZlibEncoder::new(Vec::new(), Compression::fast());
            serde_json::to_writer(&mut encoder, edit)?;
            encoder.finish()?
        } else {
            serde_json::to_vec(edit)?
        };
        write.execute(params![path, kind, data, extra])?;
        Ok(())
    };
    match paths {
        Some(paths) => paths.iter().try_for_each(&mut save),
        None => view.pending.keys().try_for_each(save),
    }
}

// Only a new source or a publisher's complete replacement needs the old
// paths enumerated. RS3 changes include explicit tombstones.
pub(super) fn write_files(
    db: &Connection,
    entries: &[FileEntry],
    changed: Option<&BTreeSet<String>>,
) -> Result<()> {
    let mut remove = db.prepare("DELETE FROM files WHERE path=?1")?;
    let mut clear_preview = db.prepare("DELETE FROM file_previews WHERE path=?1")?;
    let mut clear_times = db.prepare("DELETE FROM file_times WHERE path=?1")?;
    let mut file = db.prepare("INSERT INTO files VALUES(?1,?2,?3) ON CONFLICT(path)
         DO UPDATE SET size=excluded.size,hash=excluded.hash WHERE hash<>excluded.hash OR size<>excluded.size")?;
    let mut preview = db.prepare(
        "INSERT INTO file_previews VALUES(?1,?2) ON CONFLICT(path)
         DO UPDATE SET hash=excluded.hash WHERE hash<>excluded.hash",
    )?;
    let mut times = db.prepare(
        "INSERT INTO file_times VALUES(?1,?2) ON CONFLICT(path)
         DO UPDATE SET payload=excluded.payload WHERE payload<>excluded.payload",
    )?;
    let mut missing = match changed {
        Some(paths) => paths.clone(),
        None => db
            .prepare("SELECT path FROM files")?
            .query_map([], |r| r.get(0))?
            .collect::<rusqlite::Result<BTreeSet<String>>>()?,
    };
    for entry in entries {
        if changed.is_some() && !missing.contains(&entry.path) {
            continue;
        }
        missing.remove(&entry.path);
        entry.validate()?;
        file.execute(params![entry.path, i64::try_from(entry.size)?, entry.hash])?;
        if let Some(hash) = &entry.preview_hash {
            preview.execute(params![entry.path, hash])?;
        } else {
            clear_preview.execute([&entry.path])?;
        }
        if let Some(stamp) = &entry.times {
            times.execute(params![entry.path, serde_json::to_string(stamp)?])?;
        } else {
            clear_times.execute([&entry.path])?;
        }
    }
    for path in missing {
        remove.execute([&path])?;
        clear_preview.execute([&path])?;
        clear_times.execute([&path])?;
    }
    Ok(())
}

pub(super) fn files(db: &Connection) -> Result<Vec<FileEntry>> {
    Ok(db.prepare("SELECT f.path,f.size,f.hash,p.hash,t.payload FROM files f
         LEFT JOIN file_previews p ON p.path=f.path LEFT JOIN file_times t ON t.path=f.path ORDER BY f.path")?
        .query_map([],read_entry)?.collect::<rusqlite::Result<_>>()?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::peer::Ticket;
    use iroh::SecretKey;

    #[test]
    fn incremental_index_rolls_back_namespace_errors_and_clears_obsolete_details() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let mut cat = Catalog::open(tmp.path())?;
        let root = SecretKey::generate();
        let peer = Peer::repository(root.public());
        let member = SecretKey::generate();
        let ticket = Ticket::issue(&root, peer.share.unwrap(), member.public())?;
        let replica = Replica {
            stamp: None,
            ticket: ticket.clone(),
            block_upload: false,
            paged_upload: false,
        };
        let path = "doc";
        let mut file = FileEntry {
            path: path.into(),
            size: 1,
            hash: blake3::hash(b"x").to_string(),
            preview_hash: Some(blake3::hash(b"preview").to_string()),
            times: Some(FileTimestamps {
                modified: Some(FileTimestamp {
                    seconds: 1,
                    nanos: 0,
                }),
                created: None,
            }),
            scan: None,
        };
        let initial =
            View::default().sign(&member, &ticket, 0, path.into(), None, Some(file.clone()))?;
        cat.save_index(peer, &[], None, Some(&replica), vec![initial], false)?;
        let view = cat.member_view()?;
        file.preview_hash = None;
        file.times = None;
        let update = view.sign(&member, &ticket, 0, path.into(), None, Some(file.clone()))?;
        file.path = "doc/child".into();
        let conflict = view.sign(&member, &ticket, 0, file.path.clone(), None, Some(file))?;
        assert!(
            cat.save_index(
                peer,
                &[],
                None,
                Some(&replica),
                vec![update.clone(), conflict],
                false
            )
            .is_err()
        );
        assert_eq!(cat.member_view()?.digest(), view.digest());
        assert!(cat.lookup(path)?.1.preview_hash.is_some());
        assert!(cat.lookup(path)?.1.times.is_some());
        let written = cat.save_index(peer, &[], None, Some(&replica), vec![update], false)?;
        assert_eq!(written.len(), 1);
        assert!(cat.lookup(path)?.1.preview_hash.is_none());
        assert!(cat.lookup(path)?.1.times.is_none());
        Ok(())
    }

    #[test]
    fn migrate_legacy_view_preserves_signatures_losing_clocks_and_deletions() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = SecretKey::generate();
        let peer = Peer::repository(root.public());
        let share = peer.share.unwrap();
        let a = SecretKey::generate();
        let b = SecretKey::generate();
        let ta = Ticket::issue(&root, share, a.public())?;
        let tb = Ticket::issue(&root, share, b.public())?;
        let mut view = View::default();
        let path = "deleted";
        let file = FileEntry {
            path: path.into(),
            size: 1,
            hash: blake3::hash(b"x").to_string(),
            preview_hash: None,
            times: None,
            scan: None,
        };
        let original = view.sign(&a, &ta, 0, path.into(), None, Some(file))?;
        let first = view.sign_directory(&a, &ta, "empty".into())?;
        let second = view.sign_directory(&b, &tb, "empty".into())?;
        view.merge(&[], 0, vec![original.clone(), first, second]);
        let deleted = view.sign(&b, &tb, 0, path.into(), None, None)?;
        view.merge(&[], 0, vec![deleted.clone()]);
        let json = serde_json::to_string(&view)?;
        {
            let cat = Catalog::open(tmp.path())?;
            cat.0
                .execute("INSERT INTO source VALUES (1,?1)", [peer.to_string()])?;
            cat.0
                .execute("INSERT INTO member_view VALUES(1,?1)", [&json])?;
            cat.0.execute("DROP TABLE member_events", [])?;
            assert_eq!(serde_json::to_string(&cat.member_view()?)?, json);
        }
        for _ in 0..2 {
            let cat = Catalog::open(tmp.path())?;
            let mut restored = cat.member_view()?;
            assert_eq!(serde_json::to_string(&restored)?, json);
            assert_eq!(restored.seen["empty"].len(), 2);
            for change in restored.pending.values() {
                change.verify(root.public(), share)?;
            }
            let size: i64 = cat.0.query_row(
                "SELECT length(event) FROM member_events WHERE kind=0",
                [],
                |r| r.get(0),
            )?;
            assert!(size < serde_json::to_vec(&deleted)?.len() as i64);
            let (files, conflicts) = restored.merge(&[], 0, vec![original.clone()]);
            assert!(files.is_empty() && conflicts.is_empty());
            assert_eq!(restored.digest(), view.digest());
        }
        Ok(())
    }
}
