//! Optional image details travel separately from the publisher's signed file list.
use super::*;

#[derive(Serialize, Deserialize)]
pub(super) struct Query {
    path: String,
    hash: String,
    dimensions: bool,
    preview: bool,
    #[serde(default)]
    quality: crate::IndexQuality,
}

#[derive(Default, Serialize, Deserialize)]
pub(super) struct Details {
    dimensions: Option<[u32; 2]>,
    jpeg_hash: Option<String>,
}

pub(super) enum Source {
    Publisher(Arc<Origin>),
    Member(PathBuf, ShareId),
}

impl Source {
    fn state(&self) -> &Path {
        match self {
            Self::Publisher(origin) => &origin.state,
            Self::Member(state, _) => state,
        }
    }

    fn entry(&self, catalog: &Catalog, query: &Query) -> Option<FileEntry> {
        match self {
            Self::Publisher(origin) => origin.share.entry(&query.path, &query.hash),
            Self::Member(_, _) => {
                let (_, entry) = catalog.lookup(&query.path).ok()?;
                (entry.hash == query.hash).then_some(entry)
            }
        }
    }

    fn cached(&self, entry: &FileEntry) -> Option<Vec<u8>> {
        if let Some(hash) = &entry.preview_hash {
            let result = match self {
                Self::Publisher(origin) => origin.share.preview(hash),
                Self::Member(state, _) => thumbnail::read(state, hash),
            };
            if let Ok(bytes) = result {
                return Some(bytes);
            }
        }
        if let Self::Member(state, _) = self {
            let path = thumbnail::offline_path(state, entry);
            if path.canonicalize().ok()? != path {
                return None;
            }
            if fs::metadata(&path).ok()?.len() > thumbnail::MAX_BYTES as u64 {
                return None;
            }
            let bytes = fs::read(path).ok()?;
            if bytes.len() <= thumbnail::MAX_BYTES && bytes.starts_with(&[0xff, 0xd8, 0xff]) {
                return Some(bytes);
            }
        }
        None
    }

    fn body(&self, catalog: &Catalog, entry: &FileEntry) -> Option<fs::File> {
        match self {
            Self::Publisher(origin) => origin.share.open(entry).ok(),
            Self::Member(state, share) => {
                if let Ok((_, file)) = catalog.replica_file(*share, &entry.path, &entry.hash) {
                    return Some(file);
                }
                if state.file_name()? != ".RustSync" || catalog.is_released(entry).ok()? {
                    return None;
                }
                let path = state.parent()?.join(&entry.path);
                if path.canonicalize().ok()? != path {
                    return None;
                }
                fs::File::open(path).ok()
            }
        }
    }

    fn collect(&self, queries: Vec<Query>) -> Result<(Vec<Details>, Vec<Vec<u8>>)> {
        let catalog = Catalog::open(self.state())?;
        if let Self::Member(_, share) = self {
            ensure!(
                catalog
                    .replica_owner()?
                    .is_some_and(|(_, r)| r.ticket.share == *share),
                "share is no longer active"
            );
        }
        let options = catalog.load_storage()?.options;
        let mut results = Vec::new();
        let mut previews = Vec::new();
        let progress =
            crate::index_task::Task::new(self.state(), "为其他设备提供索引", queries.len());
        for query in queries {
            let Some(entry) = self.entry(&catalog, &query) else {
                progress.advance(1);
                results.push(Details::default());
                continue;
            };
            let mut dimensions = if query.dimensions {
                catalog.dimensions(&entry.hash)?
            } else {
                None
            };
            let mut jpeg = if query.preview {
                self.cached(&entry)
            } else {
                None
            };
            let need_preview = query.preview && jpeg.is_none();
            if options.generate_for_peers
                && (need_preview || (query.dimensions && dimensions.is_none()))
                && let Some(file) = self.body(&catalog, &entry)
                && let Some((size, data)) = thumbnail::derive(
                    file,
                    &entry,
                    need_preview,
                    if entry.preview_hash.is_some() {
                        options.quality
                    } else {
                        query.quality
                    },
                )
            {
                if query.dimensions {
                    dimensions = Some(size);
                }
                if need_preview {
                    jpeg = data;
                }
            }
            let jpeg_hash = jpeg.map(|bytes| {
                let hash = blake3::hash(&bytes).to_hex().to_string();
                previews.push(bytes);
                hash
            });
            progress.advance(1);
            results.push(Details {
                dimensions,
                jpeg_hash,
            });
        }
        Ok((results, previews))
    }
}

pub(super) async fn serve(mut send: SendStream, source: Source, batch: Vec<Query>) -> Result<()> {
    ensure!(
        (1..=PREVIEW_BATCH).contains(&batch.len()),
        "invalid image index batch"
    );
    let (details, previews) = tokio::task::spawn_blocking(move || source.collect(batch)).await??;
    write_frame(
        &mut send,
        &encode(&Response::ImageIndex(details), RESPONSE_LIMIT)?,
    )
    .await?;
    for jpeg in previews {
        write_frame(&mut send, &jpeg).await?;
    }
    send.finish()?;
    Ok(())
}

pub(super) async fn sync(conn: &Connection, state: &Path, entries: &[FileEntry]) {
    if state.file_name().is_none_or(|name| name != ".RustSync") {
        return;
    }
    if let Err(error) = fetch(conn, state, entries).await {
        eprintln!("Optional image index unavailable: {error:#}");
    }
}

async fn fetch(conn: &Connection, state: &Path, entries: &[FileEntry]) -> Result<()> {
    let catalog = Catalog::open(state)?;
    let options = catalog.load_storage()?.options;
    if !options.metadata && !options.thumbnails {
        return Ok(());
    }
    let mut seen = BTreeSet::new();
    let mut pending = Vec::new();
    for entry in entries {
        if !thumbnail::supported(&entry.path) || !seen.insert(&entry.hash) {
            continue;
        }
        let dimensions = options.metadata && catalog.dimensions(&entry.hash)?.is_none();
        let preview = options.thumbnails
            && !thumbnail::offline_path(state, entry).is_file()
            && !entry
                .preview_hash
                .as_ref()
                .is_some_and(|hash| thumbnail::path(state, hash).is_ok_and(|p| p.is_file()));
        if dimensions || preview {
            pending.push((entry, dimensions, preview));
        }
    }
    // Keep both the request and response bounded even for long UTF-8 paths.
    if pending.is_empty() {
        return Ok(());
    }
    let phase = if pending.iter().any(|(_, _, preview)| *preview) {
        "向其他设备请求缩略图和图片索引"
    } else {
        "同步图片尺寸"
    };
    let progress = crate::index_task::Task::new(state, phase, pending.len());
    let mut offset = 0;
    while offset < pending.len() {
        let current = catalog.load_storage()?.options;
        if current.quality != options.quality
            || current.thumbnails != options.thumbnails
            || current.metadata != options.metadata
        {
            break;
        }
        let mut count = PREVIEW_BATCH.min(pending.len() - offset);
        let query = loop {
            let query = Request::ImageIndex(
                pending[offset..offset + count]
                    .iter()
                    .map(|(entry, dimensions, preview)| Query {
                        path: entry.path.clone(),
                        hash: entry.hash.clone(),
                        dimensions: *dimensions,
                        preview: *preview,
                        quality: options.quality,
                    })
                    .collect(),
            );
            if count == 1 || encode(&query, REQUEST_LIMIT).is_ok() {
                break query;
            }
            count /= 2;
        };
        let batch = &pending[offset..offset + count];
        offset += count;
        if count == 1 && encode(&query, REQUEST_LIMIT).is_err() {
            continue;
        }
        let (mut recv, response) = request_within(conn, query, INDEX_TIMEOUT).await?;
        let Response::ImageIndex(details) = response else {
            break;
        };
        ensure!(details.len() == count, "wrong image index length");
        for ((entry, want_size, want_jpeg), info) in batch.iter().zip(details) {
            let bytes = if let Some(hash) = info.jpeg_hash {
                ensure!(*want_jpeg, "unexpected thumbnail");
                let data = read_payload(&mut recv, thumbnail::MAX_BYTES).await?;
                thumbnail::verify(&hash, &data)?;
                if let Some(expected) = &entry.preview_hash {
                    ensure!(expected == &hash, "thumbnail differs from signed index");
                }
                Some(data)
            } else {
                None
            };
            let current = catalog.load_storage()?.options;
            if *want_size
                && current.metadata
                && let Some(size) = info.dimensions
            {
                catalog.save_dimensions(&entry.hash, size)?;
            }
            if current.thumbnails
                && current.quality == options.quality
                && let Some(bytes) = bytes
            {
                if let Some(hash) = &entry.preview_hash {
                    thumbnail::store(state, hash, &bytes)?;
                } else {
                    thumbnail::store_offline(state, entry, &bytes)?;
                }
            }
            progress.advance(1);
        }
    }
    Ok(())
}
