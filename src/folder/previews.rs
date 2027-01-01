use super::*;
impl FolderReplica {
    pub(super) async fn index_resident(&self) -> Result<()> {
        let options = self.storage_options()?;
        if options.metadata || options.thumbnails {
            let catalog = Catalog::open(&self.receiver.state)?;
            if let Some((_, replica)) = catalog.replica_owner()? {
                let entries = catalog.replica_index(replica.ticket.share)?.1;
                self.index_local(&entries).await?;
            }
        }
        Ok(())
    }

    pub(super) async fn index_local(&self, entries: &[FileEntry]) -> Result<()> {
        let options = self.storage_options()?;
        if !options.metadata && !options.thumbnails {
            return Ok(());
        }
        let files: Vec<_> = entries
            .iter()
            .filter(|entry| crate::thumbnail::supported(&entry.path))
            .cloned()
            .collect();
        if files.is_empty() {
            return Ok(());
        }
        let state = self.receiver.state.clone();
        tokio::task::spawn_blocking(move || {
            let catalog = Catalog::open(&state)?;
            let local = catalog.resident_files()?;
            let files: Vec<_> = files
                .into_iter()
                .filter(|entry| local.get(&entry.path) == Some(&entry.hash))
                .collect();
            let progress = crate::index_task::Task::new(&state, "补充本地图片索引", files.len());
            for entry in files {
                let current = catalog.storage_config()?.options;
                if current.quality != options.quality || (!current.thumbnails && !current.metadata)
                {
                    break;
                }
                let preview = current.thumbnails
                    && !crate::thumbnail::offline_path(&state, &entry).is_file()
                    && !entry.preview_hash.as_ref().is_some_and(|hash| {
                        crate::thumbnail::path(&state, hash).is_ok_and(|p| p.is_file())
                    });
                let dimensions = current.metadata && catalog.dimensions(&entry.hash)?.is_none();
                if (preview || dimensions) && entry.size <= crate::thumbnail::MAX_INPUT_BYTES {
                    // No network fallback. Never hydrate an Explorer placeholder
                    // or assemble a large unsupported file just for a card.
                    let body = crate::storage::backend(catalog.storage_config()?.kind)
                        .open_body(&state, &entry)?;
                    if let Some((size, jpeg)) = body
                        .and_then(|f| crate::thumbnail::derive(f, &entry, preview, current.quality))
                    {
                        let latest = catalog.storage_config()?.options;
                        if dimensions && latest.metadata {
                            catalog.save_dimensions(&entry.hash, size)?;
                        }
                        if latest.thumbnails
                            && latest.quality == current.quality
                            && let Some(bytes) = jpeg
                        {
                            crate::thumbnail::store_offline(&state, &entry, &bytes)?;
                        }
                    }
                }
                progress.advance(1);
            }
            Ok(())
        })
        .await?
    }
}
