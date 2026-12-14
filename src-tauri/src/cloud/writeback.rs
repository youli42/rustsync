//! Import Explorer edits from the separate projection. Never read clean
//! placeholders while looking for changes. Missing paths are not tombstones.
use super::*;
use std::os::windows::{fs::OpenOptionsExt, io::AsRawHandle};

impl Connection {
    pub(super) fn flush_edits(&self, repo: &Repository) -> Result<()> {
        if repo.folder.pending_storage().map_err(message)?.is_some() {
            return Err("重建尚未完成，请先继续重建".into());
        }
        let mut stack = vec![self.root.clone()];
        let mut issue = None;
        while let Some(dir) = stack.pop() {
            if dir.canonicalize().map_err(message)? != dir {
                return Err("挂载目录已重定向".into());
            }
            for item in fs::read_dir(&dir).map_err(message)? {
                let item = item.map_err(message)?;
                let path = item.path();
                let meta = item.metadata().map_err(message)?;
                let name = item.file_name();
                let name = name.to_string_lossy();
                if meta.is_symlink()
                    || name.eq_ignore_ascii_case(".RustSync")
                    || name.starts_with("~$")
                    || name.eq_ignore_ascii_case("desktop.ini")
                    || meta.file_attributes() & FILE_ATTRIBUTE_TEMPORARY.0 != 0
                {
                    continue;
                }
                if meta.is_dir() {
                    stack.push(path);
                    continue;
                }
                if !meta.is_file() {
                    continue;
                }
                let relative = path
                    .strip_prefix(&self.root)
                    .map_err(message)?
                    .to_str()
                    .ok_or("无效路径")?
                    .replace('\\', "/");
                if let Err(error) = self.save_view_file(repo, &path, &relative, &meta) {
                    issue.get_or_insert_with(|| format!("{relative} · {error}"));
                }
            }
        }
        issue.map_or(Ok(()), Err)
    }

    // Never use a sparse read of a dirty placeholder as the baseline. Only
    // ranges marked modified by cldflt are authoritative local bytes.
    fn merge_edits(
        &self,
        repo: &Repository,
        path: &str,
        expected: &str,
        file: &fs::File,
    ) -> Result<fs::File> {
        let meta = file.metadata().map_err(message)?;
        let size = meta.len();
        if size == 0 {
            return file.try_clone().map_err(message);
        }
        let mut spans = vec![CF_FILE_RANGE::default(); 128];
        loop {
            let mut written = 0;
            let bytes = size_of_val(spans.as_slice());
            let result = unsafe {
                CfGetPlaceholderRangeInfo(
                    HANDLE(file.as_raw_handle()),
                    CF_PLACEHOLDER_RANGE_INFO_MODIFIED,
                    0,
                    size as i64,
                    spans.as_mut_ptr().cast(),
                    bytes as u32,
                    Some(&mut written),
                )
            };
            if result
                .as_ref()
                .is_err_and(|e| e.code() == ERROR_MORE_DATA.to_hresult())
                && spans.len() < 1_048_576
            {
                spans.resize(spans.len() * 2, CF_FILE_RANGE::default());
                continue;
            }
            result.map_err(message)?;
            if written as usize > bytes
                || !(written as usize).is_multiple_of(size_of::<CF_FILE_RANGE>())
            {
                return Err("修改范围数据无效".into());
            }
            spans.truncate(written as usize / size_of::<CF_FILE_RANGE>());
            break;
        }
        if matches!(&spans[..],[range] if range.StartingOffset==0 && range.Length>=size as i64) {
            return file.try_clone().map_err(message);
        }
        let mut merged = self
            .ctx
            .runtime
            .block_on(repo.folder.stage_edit(path, expected))
            .map_err(message)?;
        merged.set_len(size).map_err(message)?;
        let mut input = file.try_clone().map_err(message)?;
        for span in spans {
            let start = u64::try_from(span.StartingOffset).map_err(message)?;
            let n = u64::try_from(span.Length)
                .map_err(message)?
                .min(size.saturating_sub(start));
            if n == 0 {
                return Err("文件修改范围超界".into());
            }
            input.seek(SeekFrom::Start(start)).map_err(message)?;
            merged.seek(SeekFrom::Start(start)).map_err(message)?;
            if std::io::copy(&mut (&mut input).take(n), &mut merged).map_err(message)? != n {
                return Err("修改内容读取不完整".into());
            }
        }
        let mut times = fs::FileTimes::new();
        if let Ok(t) = meta.modified() {
            times = times.set_modified(t);
        }
        use std::os::windows::fs::FileTimesExt;
        if let Ok(t) = meta.created() {
            times = times.set_created(t);
        }
        merged.set_times(times).map_err(message)?;
        Ok(merged)
    }

    fn save_view_file(
        &self,
        repo: &Repository,
        path: &Path,
        relative: &str,
        meta: &fs::Metadata,
    ) -> Result<()> {
        let placeholder = meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0;
        let mut pinned = false;
        let expected = if placeholder {
            let h = Protected::open(path, CF_OPEN_FILE_FLAG_NONE)?;
            let (id, info) = h.details()?;
            pinned = info.PinState == CF_PIN_STATE_PINNED;
            if id[..32] != blake3::hash(relative.as_bytes()).as_bytes()[..] {
                return Err("检测到改名，已保留文件。请在 RustSync 中改名".into());
            }
            if info.InSyncState == CF_IN_SYNC_STATE_IN_SYNC && info.ModifiedDataSize == 0 {
                return Ok(());
            }
            Some(blake3::Hash::from_bytes(id[32..].try_into().unwrap()).to_string())
        } else {
            // Editors often replace a document by renaming a temporary file.
            // Accept that only against a revision observed by this connection.
            self.ctx
                .files
                .lock()
                .unwrap()
                .values()
                .find(|f| f.path == relative)
                .map(|f| f.content_hash.clone())
        };
        if path.canonicalize().map_err(message)? != path {
            return Err("挂载文件已重定向".into());
        }
        let file = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .share_mode(0)
            .open(path)
            .map_err(message)?;
        if let Some(hash) = expected.as_deref() {
            self.ctx
                .runtime
                .block_on(repo.folder.prepare_edit_base(relative, hash))
                .map_err(message)?;
        }
        let contents = if placeholder {
            self.merge_edits(
                repo,
                relative,
                expected.as_deref().ok_or("缺少占位文件身份")?,
                &file,
            )?
        } else {
            file.try_clone().map_err(message)?
        };
        let hash = repo
            .folder
            .commit_view_file(relative, expected.as_deref(), contents)
            .map_err(message)?;
        let id = identity(relative, &hash)?;
        let handle = HANDLE(file.as_raw_handle());
        // The exclusive handle prevents new writes between verification,
        // publication, and the transition back to an online placeholder.
        unsafe {
            if placeholder {
                CfUpdatePlaceholder(
                    handle,
                    None,
                    Some(id.as_ptr().cast()),
                    64,
                    None,
                    CF_UPDATE_FLAG_MARK_IN_SYNC,
                    None,
                    None,
                )
                .map_err(message)?;
            } else {
                CfConvertToPlaceholder(
                    handle,
                    Some(id.as_ptr().cast()),
                    64,
                    CF_CONVERT_FLAG_MARK_IN_SYNC,
                    None,
                    None,
                )
                .map_err(message)?;
            }
            if !pinned && file.metadata().map_err(message)?.len() > 0 {
                CfDehydratePlaceholder(handle, 0, -1, CF_DEHYDRATE_FLAG_NONE, None)
                    .map_err(message)?;
            }
        }
        Ok(())
    }
}
