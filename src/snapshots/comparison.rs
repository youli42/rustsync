//! Compare immutable manifests or scan the local tree once, without fetching bodies.
//! The caller retains only changed paths for stable paging, never file contents.
use super::{Manifest, manifest, scan};
use crate::{blocks, folder};
use anyhow::{Result, ensure};
use cap_std::{ambient_authority, fs::Dir};
use rusqlite::Connection;
use serde::Serialize;
use std::path::Path;

const PAGE_SIZE: usize = 50;

#[derive(Clone, Debug, Serialize)]
pub struct Difference {
    pub path: String,
    pub before: Option<i64>,
    pub after: Option<i64>,
}

#[derive(Default, Clone, Copy, Debug, Serialize)]
pub struct Summary {
    pub added: usize,
    pub modified: usize,
    pub removed: usize,
    pub unchanged: usize,
}

pub struct Comparison {
    summary: Summary,
    changes: Vec<Difference>,
}

#[derive(Debug, Serialize)]
pub struct ComparisonPage {
    pub summary: Summary,
    pub items: Vec<Difference>,
    pub more: bool,
}

impl Comparison {
    pub fn page(&self, offset: usize) -> Result<ComparisonPage> {
        ensure!(
            offset == 0 || offset < self.changes.len(),
            "比较结果页码无效"
        );
        let end = (offset + PAGE_SIZE).min(self.changes.len());
        Ok(ComparisonPage {
            summary: self.summary,
            items: self.changes[offset..end].to_vec(),
            more: end < self.changes.len(),
        })
    }
}

fn saved(db: &Connection, id: i64) -> Result<Manifest> {
    let trash: bool = db
        .query_row("SELECT trash FROM snapshots WHERE id=?1", [id], |r| {
            r.get(0)
        })
        .map_err(|e| match e {
            rusqlite::Error::QueryReturnedNoRows => anyhow::anyhow!("快照 #{id} 已不存在"),
            other => other.into(),
        })?;
    ensure!(!trash, "请选择完整快照进行比较");
    manifest(db, id)
}

/// A missing target means the current physical working tree, including
/// unsynchronized edits. Do not hold the SQLite read lock during disk I/O.
pub fn compare(directory: &Path, base: i64, target: Option<i64>) -> Result<Comparison> {
    let mut db = blocks::open(&folder::metadata_directory(directory)?)?;
    let tx = db.transaction()?;
    let old = saved(&tx, base)?;
    let saved_target = target.map(|id| saved(&tx, id)).transpose()?;
    tx.commit()?;
    let mut new = match saved_target {
        Some(files) => files,
        None => {
            let root = Dir::open_ambient_dir(directory, ambient_authority())?;
            let mut files = Manifest::new();
            scan(&root, "", &mut files)?;
            files
        }
    };
    let mut summary = Summary::default();
    let mut changes = Vec::new();
    for (path, before) in old {
        let after = new.remove(&path);
        match &after {
            Some(value) if value == &before => {
                summary.unchanged += 1;
                continue;
            }
            Some(_) => summary.modified += 1,
            None => summary.removed += 1,
        }
        changes.push(Difference {
            path,
            before: Some(before.1),
            after: after.map(|v| v.1),
        });
    }
    summary.added = new.len();
    changes.extend(new.into_iter().map(|(path, (_, size))| Difference {
        path,
        before: None,
        after: Some(size),
    }));
    changes.sort_unstable_by(|a, b| a.path.cmp(&b.path));
    Ok(Comparison { summary, changes })
}
