use super::*;
impl Catalog {
    pub fn released_batch(&self, entries: &[FileEntry]) -> Result<BTreeSet<String>> {
        let paths: Vec<_> = entries.iter().map(|entry| entry.path.as_str()).collect();
        let mut stmt = self.0.prepare_cached(
            "SELECT r.path FROM released_files r JOIN files f USING(path,hash)
            WHERE r.path IN (SELECT value FROM json_each(?1))",
        )?;
        Ok(stmt
            .query_map([serde_json::to_string(&paths)?], |row| row.get(0))?
            .collect::<rusqlite::Result<_>>()?)
    }

    // 使用单条有条件写入，防止等待网络期间已删除、重命名或释放的路径重新出现。
    pub fn complete_batch(&mut self, entries: &[(&FileEntry, bool)]) -> Result<()> {
        if entries.is_empty() {
            return Ok(());
        }
        let data = entries
            .iter()
            .map(|(file, touch)| (&file.path, &file.hash, touch))
            .collect::<Vec<_>>();
        let json = serde_json::to_string(&data)?;
        let wait = crate::measure::start("db_wait");
        let tx = self
            .0
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        drop(wait);
        let _batch = crate::measure::start("materialize_batch");
        tx.prepare_cached("INSERT OR REPLACE INTO materialized_files(path,hash)
            SELECT f.path,f.hash FROM json_each(?1) j JOIN files f
            ON f.path=json_extract(j.value,'$[0]') AND f.hash=json_extract(j.value,'$[1]')
            WHERE NOT EXISTS (SELECT 1 FROM released_files r WHERE r.path=f.path AND r.hash=f.hash)")?.execute([&json])?;
        if entries.iter().any(|(_, touch)| *touch) {
            tx.prepare_cached("DELETE FROM delta_bases WHERE path IN (
                SELECT m.path FROM json_each(?1) j JOIN materialized_files m
                ON m.path=json_extract(j.value,'$[0]') AND m.hash=json_extract(j.value,'$[1]')
                JOIN files f ON f.path=m.path AND f.hash=m.hash
                WHERE json_extract(j.value,'$[2]') AND NOT EXISTS(SELECT 1 FROM released_files r WHERE r.path=m.path AND r.hash=m.hash))")?.execute([&json])?;
            tx.prepare_cached("INSERT INTO storage_accessed(path,value)
                SELECT f.path,?2 FROM json_each(?1) j JOIN files f
                ON f.path=json_extract(j.value,'$[0]') AND f.hash=json_extract(j.value,'$[1]')
                WHERE json_extract(j.value,'$[2]') AND NOT EXISTS (SELECT 1 FROM released_files r WHERE r.path=f.path AND r.hash=f.hash)
                ON CONFLICT(path) DO UPDATE SET value=excluded.value WHERE CAST(storage_accessed.value AS INTEGER)<CAST(excluded.value AS INTEGER)")?.execute(params![json,crate::storage::now().to_string()])?;
        }
        tx.commit()?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn setup(n: usize) -> Result<(tempfile::TempDir, Catalog, Vec<FileEntry>)> {
        let tmp = tempfile::tempdir()?;
        let mut cat = Catalog::open(tmp.path())?;
        let tx = cat.0.transaction()?;
        let mut files = Vec::new();
        for i in 0..n {
            let path = format!("d/{i}");
            let hash = blake3::hash(path.as_bytes()).to_string();
            tx.execute("INSERT INTO files VALUES(?1,1,?2)", params![path, hash])?;
            files.push(serde_json::from_value(
                serde_json::json!({"path":path,"size":1,"hash":hash}),
            )?);
        }
        tx.commit()?;
        Ok((tmp, cat, files))
    }
    #[test]
    fn released_and_stale_files_are_not_reinstalled() -> Result<()> {
        let (tmp, mut cat, files) = setup(3)?;
        assert!(cat.released_batch(&files)?.is_empty());
        let other = Catalog::open(tmp.path())?;
        other.0.execute(
            "INSERT INTO released_files SELECT path,hash FROM files WHERE path='d/1'",
            [],
        )?;
        other
            .0
            .execute("UPDATE files SET hash='different' WHERE path='d/0'", [])?;
        cat.complete_batch(&files.iter().map(|f| (f, true)).collect::<Vec<_>>())?;
        drop(cat);
        assert_eq!(
            other.released_batch(&files)?,
            BTreeSet::from(["d/1".into()])
        );
        assert_eq!(
            other.materialized_files()?,
            BTreeMap::from([("d/2".into(), files[2].hash.clone())])
        );
        assert_eq!(other.load_storage()?.accessed.len(), 1);
        Ok(())
    }

    #[test]
    #[ignore = "一万文件 SQLite 对照"]
    fn benchmark_batches() -> Result<()> {
        let (_tmp, mut cat, files) = setup(10000)?;
        let start = Instant::now();
        for f in &files {
            assert!(!cat.is_released(f)?);
            cat.mark_materialized(f)?;
        }
        let before = start.elapsed();
        let expected = cat.materialized_files()?;
        cat.0.execute("DELETE FROM materialized_files", [])?;
        let start = Instant::now();
        for chunk in files.chunks(128) {
            assert!(cat.released_batch(chunk)?.is_empty());
            cat.complete_batch(&chunk.iter().map(|f| (f, false)).collect::<Vec<_>>())?;
        }
        eprintln!(
            "10k SQL: 20000 statements/10000 commits {before:?}; 158 statements/79 commits {:?}",
            start.elapsed()
        );
        assert_eq!(expected, cat.materialized_files()?);
        Ok(())
    }
}
