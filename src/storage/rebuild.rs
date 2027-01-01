//! A durable target lets a retry resume even after only some heads changed
//! representation. No working file is detached until all histories convert.
use std::{fs::File, path::Path};

use anyhow::{Context, Result, ensure};
use cap_std::fs::Dir;

use super::{StorageKind, StorageLayout, backend, cache, compat};
use crate::{
    blocks,
    catalog::{self, Catalog, FileEntry},
    folder,
};

struct Head {
    entry: FileEntry,
    working: bool,
}

pub(crate) struct Plan {
    pending: StorageLayout,
    target: StorageKind,
    heads: Vec<Head>,
}

impl Plan {
    // Caller holds the replication and sync locks through finish.
    pub fn begin(catalog: &mut Catalog, root: &Dir, target: StorageKind) -> Result<Self> {
        let source = catalog.storage_config()?;
        ensure!(
            source.rebuilding.is_none_or(|kind| kind == target),
            "请先完成上一次重建"
        );
        let entries = catalog.resident_entries()?;
        let (mut scan, complete) = catalog::scan_working_tree(root, None, true)?;
        ensure!(complete, "无法完整扫描工作目录，请检查文件占用或权限后重试");
        let mut heads = Vec::with_capacity(entries.len());
        for entry in entries {
            let file = scan.remove(&entry.path);
            ensure!(
                file.as_ref().is_none_or(|f| f.hash == entry.hash),
                "「{}」有未同步的内容，请先同步",
                entry.path
            );
            heads.push(Head {
                working: file.is_some(),
                entry,
            });
        }
        if let Some((path, _)) = scan.first_key_value() {
            anyhow::bail!("「{path}」有未同步的内容，请先同步");
        }
        let pending = StorageLayout {
            rebuilding: Some(target),
            ..source
        };
        catalog.replace_layout(source, pending)?;
        Ok(Self {
            pending,
            target,
            heads,
        })
    }

    fn output(&self) -> StorageLayout {
        let mut options = compat::upgraded_options(self.pending);
        options.block_store = self.target == StorageKind::Blocks;
        StorageLayout {
            kind: Some(self.target),
            rebuilding: None,
            options,
        }
    }

    pub fn convert(&self, state: &Path, root: &Dir, directory: &Path) -> Result<()> {
        let options = self.output().options;
        let mut db = blocks::open(state)?;
        let task = crate::index_task::Task::new(state, "重建仓库存储", self.heads.len());
        for Head { entry, working } in &self.heads {
            match self.target {
                StorageKind::Blocks => {
                    let source = if *working {
                        root.open(&entry.path)?.into_std()
                    } else {
                        self.source_body(state, entry)?
                    };
                    cache::record_packed(state, &mut db, entry, source, options.history_limit)?;
                }
                StorageKind::Files => {
                    if !working {
                        restore_resident(root, directory, entry, self.source_body(state, entry)?)?;
                    }
                    ensure!(
                        folder::hash_file(root, &entry.path)?.as_ref() == Some(&entry.hash),
                        "恢复时文件已改变"
                    );
                    blocks::save_head(&mut db, entry, None, options.history_limit)?;
                    cache::retire_plain(state, &db, entry)?;
                }
            }
            task.advance(1);
        }
        drop(task);
        blocks::convert_history(&mut db, options.block_store)?;
        if self.target == StorageKind::Blocks {
            for head in self.heads.iter().filter(|head| head.working) {
                let entry = &head.entry;
                folder::remove_verified(root, state, &entry.path, &entry.hash)?;
            }
        }
        Ok(())
    }

    fn source_body(&self, state: &Path, entry: &FileEntry) -> Result<File> {
        backend(self.pending.kind)
            .open_body(state, entry)?
            .with_context(|| format!("「{}」缺少可验证的本地内容", entry.path))
    }

    pub fn finish(self, catalog: &mut Catalog) -> Result<()> {
        catalog.replace_layout(self.pending, self.output())
    }
}

pub(crate) fn restore_resident(
    root: &Dir,
    directory: &Path,
    entry: &FileEntry,
    source: File,
) -> Result<()> {
    crate::network::prepare_target(root, Path::new(&entry.path))?;
    let (mut tmp, _) = folder::temporary_slot(root, directory, "staging")?;
    blocks::copy_checked(source, tmp.as_file_mut(), &entry.hash, entry.size)?;
    folder::apply_times(tmp.as_file(), entry)?;
    tmp.as_file_mut().sync_all()?;
    tmp.persist_noclobber(directory.join(&entry.path))?;
    Ok(())
}
