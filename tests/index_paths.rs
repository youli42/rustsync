use anyhow::Result;
use rustsync::{FolderReplica, Receiver};
use std::fs;

#[tokio::test]
async fn changing_one_path_does_not_rewrite_unchanged_index_rows() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let receiver = Receiver::open_device(&tmp.path().join("device"))?;
    let root = tmp.path().join("files");
    fs::create_dir(&root)?;
    for i in 0..32 {
        fs::write(root.join(format!("{i}.txt")), format!("v{i}"))?;
    }
    let folder = FolderReplica::open(&receiver, &root)?;
    folder.initialize_files()?;
    let key = folder.create_repository().await?;
    let db = rusqlite::Connection::open(root.join(".RustSync/index.sqlite3"))?;
    db.execute_batch("CREATE TABLE audit(name, path);")?;
    for table in ["files", "file_times", "file_previews", "member_events"] {
        for (op, row) in [("INSERT", "new"), ("DELETE", "old"), ("UPDATE", "new")] {
            db.execute_batch(&format!(
                "CREATE TRIGGER watch_{table}_{op} AFTER {op} ON {table} BEGIN
                 INSERT INTO audit VALUES('{table}',{row}.path); END;"
            ))?;
        }
    }
    for change in [true, false] {
        if change {
            fs::write(root.join("2.txt"), "new contents")?;
        } else {
            fs::remove_file(root.join("2.txt"))?;
        }
        Box::pin(folder.sync(&key, true, true)).await?;
        let paths = db
            .prepare("SELECT DISTINCT path FROM audit ORDER BY path")?
            .query_map([], |r| r.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        assert_eq!(paths, ["2.txt"]);
        assert_eq!(
            folder.index()?.unwrap().files.len(),
            if change { 32 } else { 31 }
        );
        db.execute("DELETE FROM audit", [])?;
    }
    Ok(())
}
