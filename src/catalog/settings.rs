//! 仓库配置与按路径增长的状态分离。迁移、版本号和原记录替换在同一事务提交。
use super::*;
use crate::storage::{Availability, Storage, StorageLayout};

fn migrated(db: &Connection) -> Result<bool> {
    if !db.table_exists(None, "storage_schema")? {
        return Ok(false);
    }
    let v: i64 = db.query_row("SELECT version FROM storage_schema WHERE id=1", [], |r| {
        r.get(0)
    })?;
    ensure!(v == 1, "不支持的存储配置版本 {v}");
    Ok(true)
}
pub(super) fn migrate(db: &mut Connection) -> Result<()> {
    if migrated(db)? {
        return Ok(());
    }
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    if migrated(&tx)? {
        return Ok(());
    }
    let old = read_config(&tx)?;
    tx.execute_batch(
        "CREATE TABLE storage_schema(id INTEGER PRIMARY KEY CHECK(id=1), version INTEGER NOT NULL);
        CREATE TABLE storage_accessed(path TEXT PRIMARY KEY, value TEXT NOT NULL) WITHOUT ROWID;
        CREATE TABLE storage_policies(path TEXT PRIMARY KEY, value TEXT NOT NULL) WITHOUT ROWID;
        CREATE TABLE storage_view_dirs(path TEXT PRIMARY KEY, value TEXT NOT NULL) WITHOUT ROWID;
        CREATE TABLE storage_managed_dirs(path TEXT PRIMARY KEY) WITHOUT ROWID;
        CREATE TABLE storage_view_deletes(path TEXT PRIMARY KEY, value TEXT NOT NULL) WITHOUT ROWID;
        CREATE TABLE storage_view_moves(path TEXT PRIMARY KEY, value TEXT NOT NULL) WITHOUT ROWID;",
    )?;
    write(&tx, &Storage::default(), &old)?;
    tx.execute("INSERT INTO storage_schema VALUES(1,1)", [])?;
    tx.commit()?;
    Ok(())
}

fn read_map<T: serde::de::DeserializeOwned>(
    db: &Connection,
    name: &str,
) -> Result<BTreeMap<String, T>> {
    let mut stmt = db.prepare(&format!("SELECT path,value FROM storage_{name}"))?;
    let mut rows = stmt.query([])?;
    let mut result = BTreeMap::new();
    while let Some(row) = rows.next()? {
        result.insert(
            row.get(0)?,
            serde_json::from_str(row.get_ref(1)?.as_str()?)?,
        );
    }
    Ok(result)
}
pub(super) fn read_storage(db: &Connection) -> Result<Storage> {
    let snapshot = db
        .is_autocommit()
        .then(|| db.unchecked_transaction())
        .transpose()?;
    let mut settings = read_config(db)?;
    settings.accessed = read_map(db, "accessed")?;
    settings.policies = read_map(db, "policies")?;
    settings.view_dirs = read_map(db, "view_dirs")?;
    settings.view_deletes = read_map(db, "view_deletes")?;
    settings.view_moves = read_map(db, "view_moves")?;
    settings.managed_dirs = db
        .prepare("SELECT path FROM storage_managed_dirs")?
        .query_map([], |row| row.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    if let Some(tx) = snapshot {
        tx.commit()?
    }
    Ok(settings)
}

fn changes<T: Serialize + PartialEq>(
    db: &Connection,
    name: &str,
    old: &BTreeMap<String, T>,
    new: &BTreeMap<String, T>,
) -> Result<()> {
    let mut remove = db.prepare_cached(&format!("DELETE FROM storage_{name} WHERE path=?1"))?;
    let mut put = db.prepare_cached(&format!(
        "INSERT OR REPLACE INTO storage_{name} VALUES(?1,?2)"
    ))?;
    for path in old.keys().filter(|k| !new.contains_key(*k)) {
        remove.execute([path])?;
    }
    for (path, value) in new {
        if old.get(path) != Some(value) {
            put.execute(params![path, serde_json::to_string(value)?])?;
        }
    }
    Ok(())
}

pub(super) fn write(db: &Connection, old: &Storage, new: &Storage) -> Result<()> {
    ensure!(!db.is_autocommit(), "保存配置需要事务");
    changes(db, "accessed", &old.accessed, &new.accessed)?;
    changes(db, "policies", &old.policies, &new.policies)?;
    changes(db, "view_dirs", &old.view_dirs, &new.view_dirs)?;
    changes(db, "view_deletes", &old.view_deletes, &new.view_deletes)?;
    changes(db, "view_moves", &old.view_moves, &new.view_moves)?;
    for path in old.managed_dirs.difference(&new.managed_dirs) {
        db.execute("DELETE FROM storage_managed_dirs WHERE path=?1", [path])?;
    }
    for path in new.managed_dirs.difference(&old.managed_dirs) {
        db.execute("INSERT INTO storage_managed_dirs VALUES(?1)", [path])?;
    }
    write_layout(db, new.layout())
}

fn write_layout(db: &Connection, new: StorageLayout) -> Result<()> {
    let payload =
        serde_json::json!({"options":new.options,"kind":new.kind,"rebuilding":new.rebuilding});
    db.execute("INSERT INTO storage_settings VALUES(1,?1) ON CONFLICT(id) DO UPDATE SET payload=excluded.payload WHERE payload<>excluded.payload",[payload.to_string()])?;
    Ok(())
}

impl Catalog {
    pub fn storage_config(&self) -> Result<StorageLayout> {
        Ok(read_config(&self.0)?.layout())
    }

    // Compare the snapshot under the writer lock. A long scan must not overwrite
    // newer options. Keep the baseline and projection journal in the same commit
    // as the marker, without loading every per-path policy or access time.
    pub fn replace_layout(&mut self, expected: StorageLayout, next: StorageLayout) -> Result<()> {
        let tx = self
            .0
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let current = read_config(&tx)?.layout();
        // Two openers may try to upgrade the same untyped repository.
        if current == next && expected.rebuilding.is_none() && next.rebuilding.is_none() {
            return Ok(());
        }
        ensure!(current == expected, "存储配置已变化，请重试");
        if next.rebuilding.is_some() {
            ensure!(
                !tx.query_row(
                    "SELECT EXISTS(SELECT 1 FROM storage_view_deletes)",
                    [],
                    |row| row.get::<_, bool>(0)
                )?,
                "请先处理挂载目录中的待确认删除"
            );
            tx.execute("DELETE FROM working_copy", [])?;
        } else if expected.rebuilding.is_some() {
            tx.execute("DELETE FROM storage_view_moves", [])?;
        }
        write_layout(&tx, next)?;
        tx.commit()?;
        Ok(())
    }
    pub fn touch(&self, path: &str) -> Result<()> {
        self.0.execute(
            "INSERT OR REPLACE INTO storage_accessed VALUES (?1,?2)",
            params![path, crate::storage::now().to_string()],
        )?;
        Ok(())
    }
    pub fn set_policy(&mut self, path: &str, policy: Availability) -> Result<()> {
        let tx = self
            .0
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        if path.is_empty() {
            tx.execute("DELETE FROM storage_policies", [])?;
        } else {
            // SQLite BINARY 排序中，'/' 的后继为 '0'。路径中的 % 和 _ 按字面处理。
            tx.execute(
                "DELETE FROM storage_policies WHERE path>=?1 AND path<?2",
                [format!("{path}/"), format!("{path}0")],
            )?;
        }
        tx.execute(
            "INSERT OR REPLACE INTO storage_policies VALUES (?1,?2)",
            params![path, serde_json::to_string(&policy)?],
        )?;
        tx.execute(
            "INSERT OR REPLACE INTO storage_accessed VALUES (?1,?2)",
            params![path, crate::storage::now().to_string()],
        )?;
        tx.commit()?;
        Ok(())
    }
    pub fn current_policy(&self, path: &str) -> Result<Option<Availability>> {
        let mut parents = vec![path];
        while let Some((parent, _)) = parents.last().unwrap().rsplit_once('/') {
            parents.push(parent);
        }
        parents.push("");
        let mut stmt=self.0.prepare_cached("SELECT value FROM storage_policies WHERE path IN (SELECT value FROM json_each(?1)) ORDER BY length(path) DESC LIMIT 1")?;
        let value: Option<String> = stmt
            .query_row([serde_json::to_string(&parents)?], |r| r.get(0))
            .optional()?;
        value
            .map(|json| serde_json::from_str(&json).map_err(Into::into))
            .transpose()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn legacy(data: &str) -> Result<Connection> {
        let db = Connection::open_in_memory()?;
        db.execute(
            "CREATE TABLE storage_settings(id INTEGER PRIMARY KEY,payload TEXT NOT NULL)",
            [],
        )?;
        db.execute("INSERT INTO storage_settings VALUES(1,?1)", [data])?;
        Ok(db)
    }
    #[test]
    fn rollback_and_migrate_paths() -> Result<()> {
        let data = r#"{"accessed":{"a":123},"policies":{"a":"pinned"},"managed_dirs":["x"],"view_moves":{"file":["a","b"]},"view_deletes":{"c":"d"},"view_dirs":{"x":["id","v"]}}"#;
        let mut db = legacy(data)?;
        db.execute_batch("CREATE TRIGGER fail BEFORE UPDATE ON storage_settings BEGIN SELECT RAISE(ABORT,'fault'); END;")?;
        assert!(migrate(&mut db).is_err());
        assert!(!migrated(&db)?);
        assert_eq!(
            data,
            db.query_row("SELECT payload FROM storage_settings", [], |r| r
                .get::<_, String>(0))?
        );
        db.execute("DROP TRIGGER fail", [])?;
        migrate(&mut db)?;
        migrate(&mut db)?;
        let mut cat = Catalog(db, Default::default());
        let saved = cat.load_storage()?;
        assert_eq!(saved.accessed["a"], 123);
        assert_eq!(saved.policy("a/file"), Some(Availability::Pinned));
        assert_eq!(saved.view_moves["file"].1, "b");
        assert_eq!(saved.view_deletes["c"], "d");
        assert_eq!(saved.view_dirs["x"].0, "id");
        assert!(saved.managed_dirs.contains("x"));
        cat.0.execute_batch("CREATE TRIGGER fail BEFORE UPDATE ON storage_settings BEGIN SELECT RAISE(ABORT,'fault'); END;")?;
        cat.touch("a/file")?;
        cat.set_policy("a%/test", Availability::Online)?;
        cat.set_policy("a%", Availability::Pinned)?;
        assert_eq!(cat.current_policy("a%/test")?, Some(Availability::Pinned));
        cat.set_policy("", Availability::Offline)?;
        assert_eq!(cat.current_policy("a/file")?, Some(Availability::Offline));
        Ok(())
    }
    #[test]
    fn stale_layout_cannot_start_or_finish_a_rebuild() -> Result<()> {
        use crate::StorageKind::{Blocks, Files};

        let tmp = tempfile::tempdir()?;
        let mut catalog = Catalog::open(tmp.path())?;
        let initial = catalog.storage_config()?;
        let files = StorageLayout {
            kind: Some(Files),
            ..initial
        };
        catalog.replace_layout(initial, files)?;
        catalog.replace_layout(initial, files)?;
        catalog.remember_working_copy("baseline")?;
        let mut edited = files;
        edited.options.history_limit = 9;
        Catalog::open(tmp.path())?.replace_layout(files, edited)?;
        let pending = StorageLayout {
            rebuilding: Some(Blocks),
            ..files
        };
        assert!(catalog.replace_layout(files, pending).is_err());
        assert_eq!(catalog.working_copy()?.as_deref(), Some("baseline"));
        assert_eq!(catalog.storage_config()?, edited);

        let active = StorageLayout {
            rebuilding: Some(Blocks),
            ..edited
        };
        catalog.replace_layout(edited, active)?;
        assert!(catalog.working_copy()?.is_none());
        assert!(catalog.replace_layout(pending, files).is_err());
        assert_eq!(catalog.storage_config()?, active);
        Ok(())
    }

    #[test]
    #[ignore = "十万路径对照"]
    fn benchmark_access() -> Result<()> {
        let mut old = Storage::default();
        for i in 0..100_000 {
            old.accessed.insert(format!("dir/{i}"), i);
        }
        let mut db = legacy(&serde_json::to_string(&old)?)?;
        let start = Instant::now();
        for i in 0..10 {
            let mut row = read_config(&db)?;
            row.accessed.insert("dir/0".into(), i);
            db.execute(
                "UPDATE storage_settings SET payload=?1",
                [serde_json::to_string(&row)?],
            )?;
        }
        let before = start.elapsed();
        migrate(&mut db)?;
        let cat = Catalog(db, Default::default());
        let start = Instant::now();
        for _ in 0..10 {
            cat.touch("dir/0")?;
        }
        eprintln!(
            "100k paths, 10 updates: JSON {before:?}, rows {:?}",
            start.elapsed()
        );
        assert_eq!(cat.load_storage()?.accessed.len(), 100_000);
        Ok(())
    }
}
