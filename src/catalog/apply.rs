//! 应用队列和已认证的仓库索引在同一事务更新。仅受监控的分块仓库可跳过全量核对。
use super::*;

pub(super) fn init(db: &Connection) -> Result<()> {
    db.execute_batch("CREATE TABLE IF NOT EXISTS apply_state(id INTEGER PRIMARY KEY CHECK(id=1),serial INTEGER NOT NULL,head BLOB);
        CREATE TABLE IF NOT EXISTS apply_queue(path TEXT PRIMARY KEY) WITHOUT ROWID;
        CREATE TRIGGER IF NOT EXISTS apply_mode AFTER INSERT ON sync_preferences BEGIN UPDATE apply_state SET serial=serial+1,head=NULL; END;
        CREATE TRIGGER IF NOT EXISTS apply_config AFTER UPDATE ON storage_settings BEGIN UPDATE apply_state SET serial=serial+1,head=NULL; END;
        CREATE TRIGGER IF NOT EXISTS apply_forget AFTER DELETE ON materialized_files BEGIN
            UPDATE apply_state SET serial=serial+1;
            INSERT OR IGNORE INTO apply_queue VALUES(OLD.path);
        END;
        CREATE TRIGGER IF NOT EXISTS apply_release AFTER INSERT ON released_files BEGIN
            UPDATE apply_state SET serial=serial+1;
            INSERT OR IGNORE INTO apply_queue VALUES(NEW.path);
        END;
        CREATE TRIGGER IF NOT EXISTS apply_policy_set AFTER INSERT ON storage_policies WHEN EXISTS(SELECT 1 FROM apply_state) BEGIN
            UPDATE apply_state SET serial=serial+1,head=CASE WHEN NEW.path='' THEN NULL ELSE head END;
            INSERT OR IGNORE INTO apply_queue SELECT path FROM files WHERE path=NEW.path OR (path>=NEW.path||'/' AND path<NEW.path||'0');
        END;
        CREATE TRIGGER IF NOT EXISTS apply_policy_clear AFTER DELETE ON storage_policies WHEN EXISTS(SELECT 1 FROM apply_state) BEGIN
            UPDATE apply_state SET serial=serial+1,head=CASE WHEN OLD.path='' THEN NULL ELSE head END;
            INSERT OR IGNORE INTO apply_queue SELECT path FROM files WHERE path=OLD.path OR (path>=OLD.path||'/' AND path<OLD.path||'0');
        END;")?;
    Ok(())
}

pub(super) fn record(
    db: &Connection,
    incremental: bool,
    changes: &[crate::changes::Change],
) -> Result<()> {
    if !incremental || changes.iter().any(|c| c.directory) {
        db.execute("UPDATE apply_state SET serial=serial+1,head=NULL", [])?;
    } else if db
        .query_row(
            "UPDATE apply_state SET serial=serial+1 RETURNING head IS NOT NULL",
            [],
            |r| r.get::<_, bool>(0),
        )
        .optional()?
        .unwrap_or(false)
    {
        let mut stmt = db.prepare("INSERT OR IGNORE INTO apply_queue VALUES(?1)")?;
        for c in changes {
            stmt.execute([&c.path])?;
        }
    }
    Ok(())
}

pub(crate) struct Apply {
    pub serial: i64,
    pub subset: Option<BTreeSet<String>>,
}

impl Catalog {
    pub fn apply_serial(&self) -> Result<Option<i64>> {
        Ok(self
            .0
            .query_row("SELECT serial FROM apply_state WHERE id=1", [], |r| {
                r.get(0)
            })
            .optional()?)
    }

    // Another merge may have committed after the network snapshot was read.
    // A later serial change prevents acknowledgement even if it arrives here.
    pub fn queued_files(&self, paths: &BTreeSet<String>) -> Result<Vec<FileEntry>> {
        if paths.is_empty() {
            return Ok(Vec::new());
        }
        let mut stmt = self.0.prepare(
            "SELECT f.path,f.size,f.hash,p.hash,t.payload FROM files f
             LEFT JOIN file_previews p ON p.path=f.path
             LEFT JOIN file_times t ON t.path=f.path
             WHERE f.path IN (SELECT value FROM json_each(?1)) ORDER BY f.path",
        )?;
        Ok(stmt
            .query_map([serde_json::to_string(paths)?], read_entry)?
            .collect::<rusqlite::Result<_>>()?)
    }

    pub fn begin_apply(&mut self, monitored: bool) -> Result<Apply> {
        let tx = self
            .0
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute("INSERT OR IGNORE INTO apply_state VALUES(1,0,NULL)", [])?;
        let (serial, token): (i64, Option<Vec<u8>>) = tx.query_row(
            "SELECT serial,head FROM apply_state WHERE id=1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        let subset = if monitored && token.is_some() && token == crate::blocks::head_token(&self.1)?
        {
            let paths = tx
                .prepare("SELECT path FROM apply_queue LIMIT 4097")?
                .query_map([], |r| r.get(0))?
                .collect::<rusqlite::Result<BTreeSet<String>>>()?;
            (paths.len() <= 4096).then_some(paths)
        } else {
            None
        };
        if subset.is_none() {
            tx.execute("UPDATE apply_state SET head=NULL", [])?;
        }
        tx.commit()?;
        Ok(Apply { serial, subset })
    }

    pub fn acknowledge(&mut self, serial: i64) -> Result<()> {
        let token = crate::blocks::head_token(&self.1)?;
        let tx = self
            .0
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        if tx.execute(
            "UPDATE apply_state SET head=?1 WHERE serial=?2",
            params![token, serial],
        )? == 1
        {
            tx.execute("DELETE FROM apply_queue", [])?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn materialized_subset(
        &self,
        paths: &BTreeSet<String>,
    ) -> Result<BTreeMap<String, String>> {
        Ok(self.0.prepare("SELECT path,hash FROM materialized_files WHERE path IN (SELECT value FROM json_each(?1))")?.query_map([serde_json::to_string(paths)?],|r|Ok((r.get(0)?,r.get(1)?)))?.collect::<rusqlite::Result<_>>()?)
    }
}

#[cfg(test)]
pub(crate) fn select(entries: &[FileEntry], paths: &BTreeSet<String>) -> Vec<FileEntry> {
    paths
        .iter()
        .filter_map(|path| {
            entries
                .binary_search_by(|entry| entry.path.cmp(path))
                .ok()
                .map(|i| entries[i].clone())
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn checkpoints_cannot_hide_late_policy_changes() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let mut cat = Catalog::open(temp.path())?;
        let blocks = crate::blocks::open(temp.path())?;
        blocks.execute(
            "INSERT INTO versions(path,hash,size,recorded,current) VALUES('d/a','a',1,0,1)",
            [],
        )?;
        cat.0.execute("INSERT INTO files VALUES('d/a',1,'a')", [])?;
        let initial = cat.begin_apply(true)?;
        assert!(initial.subset.is_none());
        cat.acknowledge(initial.serial)?;
        let full = cat.begin_apply(false)?;
        record(&cat.0, true, &[])?;
        cat.acknowledge(full.serial)?;
        let retry = cat.begin_apply(true)?;
        assert!(retry.subset.is_none());
        cat.acknowledge(retry.serial)?;
        let idle = cat.begin_apply(true)?;
        assert!(idle.subset.unwrap().is_empty());
        cat.set_policy("d", crate::Availability::Pinned)?;
        cat.acknowledge(idle.serial)?;
        let paths = cat.begin_apply(true)?.subset.unwrap();
        assert_eq!(paths, BTreeSet::from(["d/a".into()]));
        assert_eq!(cat.queued_files(&paths)?[0].hash, "a");
        cat.0
            .execute("UPDATE files SET hash='later' WHERE path='d/a'", [])?;
        assert_eq!(cat.queued_files(&paths)?[0].hash, "later");
        cat.0.execute("DELETE FROM files WHERE path='d/a'", [])?;
        assert!(cat.queued_files(&paths)?.is_empty());
        blocks.execute("DELETE FROM versions", [])?;
        assert!(cat.begin_apply(true)?.subset.is_none());
        Ok(())
    }
    #[test]
    #[ignore = "十万文件应用阶段"]
    fn compare_apply() {
        let entries: Vec<_> = (0u64..100_000)
            .map(|n| FileEntry {
                path: format!("docs/{n:06}"),
                hash: blake3::hash(&n.to_le_bytes()).to_string(),
                size: 1,
                preview_hash: None,
                times: None,
                scan: None,
            })
            .collect();
        for paths in [BTreeSet::new(), BTreeSet::from(["docs/052314".to_string()])] {
            let start = Instant::now();
            let all = entries
                .iter()
                .filter(|f| paths.contains(&f.path))
                .map(|f| &f.hash)
                .collect::<Vec<_>>();
            let full = start.elapsed();
            let start = Instant::now();
            let delta = select(&entries, &paths);
            eprintln!(
                "full={} {full:?}, selected={} {:?}",
                entries.len(),
                delta.len(),
                start.elapsed()
            );
            assert_eq!(all, delta.iter().map(|f| &f.hash).collect::<Vec<_>>());
        }
    }
    // 每个模式单独启动测试程序，便于测进程峰值。索引中只存元数据，不制造十万份重复文件。
    #[test]
    #[ignore = "十万文件 SQLite 应用对照"]
    fn large_apply_index() -> Result<()> {
        let mode = std::env::var("RS_APPLY_CASE").unwrap_or_else(|_| "incremental-edit".into());
        let incremental = mode.starts_with("incremental-");
        let edit = mode.ends_with("-edit");
        let temp = tempfile::tempdir()?;
        let mut cat = Catalog::open(temp.path())?;
        let mut blocks = crate::blocks::open(temp.path())?;
        let index = cat.0.transaction()?;
        let versions = blocks.transaction()?;
        let mut entries = Vec::new();
        for n in 0..100_000u64 {
            let path = format!("docs/{n:06}");
            let hash = blake3::hash(&n.to_le_bytes()).to_string();
            index
                .prepare_cached("INSERT INTO files VALUES(?1,8,?2)")?
                .execute(params![path, hash])?;
            versions
                .prepare_cached(
                    "INSERT INTO versions(path,hash,size,recorded,current) VALUES(?1,?2,8,0,1)",
                )?
                .execute(params![path, hash])?;
            entries.push(FileEntry {
                path,
                hash,
                size: 8,
                preview_hash: None,
                times: None,
                scan: None,
            });
        }
        index.execute(
            "INSERT INTO materialized_files SELECT path,hash FROM files",
            [],
        )?;
        index.commit()?;
        versions.commit()?;
        drop(blocks);
        let initial = cat.begin_apply(true)?;
        cat.acknowledge(initial.serial)?;
        if edit {
            let file = &mut entries[52314];
            file.hash = blake3::hash(b"new edit").to_string();
            let tx = cat.0.transaction()?;
            tx.execute(
                "UPDATE files SET hash=?1 WHERE path=?2",
                params![file.hash, file.path],
            )?;
            tx.execute("UPDATE apply_state SET serial=serial+1", [])?;
            tx.execute("INSERT INTO apply_queue VALUES(?1)", [&file.path])?;
            tx.commit()?;
        }
        let start = Instant::now();
        let apply = cat.begin_apply(incremental)?;
        assert_eq!(apply.subset.is_some(), incremental);
        let (manifest, stored) = if let Some(paths) = apply.subset {
            entries = select(&entries, &paths);
            (
                cat.materialized_subset(&paths)?,
                crate::blocks::stored_subset(temp.path(), &entries)?,
            )
        } else {
            (
                cat.materialized_files()?,
                crate::blocks::cached_hashes(temp.path())?,
            )
        };
        let needed = entries
            .iter()
            .filter(|e| manifest.get(&e.path) != Some(&e.hash) && !stored.contains(&e.hash))
            .map(|e| e.path.as_str())
            .collect::<Vec<_>>();
        eprintln!(
            "APPLY {mode} visited={} us={} needed={needed:?}",
            entries.len(),
            start.elapsed().as_micros()
        );
        assert_eq!(
            entries.len(),
            if incremental {
                usize::from(edit)
            } else {
                100_000
            }
        );
        if edit {
            assert_eq!(needed, ["docs/052314"])
        } else {
            assert!(needed.is_empty())
        }
        Ok(())
    }
}
