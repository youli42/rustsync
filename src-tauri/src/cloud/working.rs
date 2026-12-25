//! Explorer metadata for a Files repository. No conversion here may discard
//! user bytes. Normal folder sync still owns versions, conflicts and release.
use super::*;
use rustsync::Availability;
use std::os::windows::{fs::OpenOptionsExt, io::AsRawHandle};

fn open_directory(path: &Path) -> Result<fs::File> {
    let attrs = fs::symlink_metadata(path).map_err(message)?;
    if !attrs.is_dir() || attrs.is_symlink() || path.canonicalize().map_err(message)? != path {
        return Err("文件夹已重定向或被替换".into());
    }
    fs::OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS.0 | FILE_FLAG_OPEN_REPARSE_POINT.0)
        .open(path)
        .map_err(message)
}

fn convert(handle: HANDLE, id: &Identity) -> Result<()> {
    unsafe {
        CfConvertToPlaceholder(
            handle,
            Some(id.as_ptr().cast()),
            id.len() as u32,
            CF_CONVERT_FLAG_MARK_IN_SYNC,
            None,
            None,
        )
    }
    .map_err(message)
}

fn pin(handle: HANDLE, state: CF_PIN_STATE) -> Result<()> {
    unsafe { CfSetPinState(handle, state, CF_SET_PIN_FLAG_NONE, None) }.map_err(message)
}

pub(super) fn exclude_metadata(root: &Path) -> Result<()> {
    let path = root.join(".RustSync");
    let dir = open_directory(&path)?;
    let handle = HANDLE(dir.as_raw_handle());
    let attrs = dir.metadata().map_err(message)?.file_attributes();
    if attrs & FILE_ATTRIBUTE_HIDDEN.0 == 0 {
        let info = FILE_BASIC_INFO {
            FileAttributes: attrs | FILE_ATTRIBUTE_HIDDEN.0,
            ..Default::default()
        };
        unsafe {
            SetFileInformationByHandle(
                handle,
                FileBasicInfo,
                (&raw const info).cast(),
                size_of_val(&info) as u32,
            )
        }
        .map_err(message)?;
    }
    let id = identity(
        ".RustSync",
        &blake3::hash(b"rustsync/internal/v1").to_string(),
    )?;
    if attrs & FILE_ATTRIBUTE_REPARSE_POINT.0 == 0 {
        convert(handle, &id)?;
    } else {
        let (old, state) = Protected::open(&path, CF_OPEN_FILE_FLAG_NONE)?.details()?;
        if old != id {
            return Err("内部目录标识不匹配".into());
        }
        if state.PinState == CF_PIN_STATE_EXCLUDED {
            return Ok(());
        }
    }
    pin(handle, CF_PIN_STATE_EXCLUDED)
}

pub(super) fn mark_directory(root: &Path, relative: &str) -> Result<()> {
    if !root.join(relative).try_exists().map_err(message)? {
        // FolderReplica creates the directory after accepting the signed tree.
        return Ok(());
    }
    let path = safe_parent(root, relative)?;
    let dir = open_directory(&path)?;
    let handle = HANDLE(dir.as_raw_handle());
    let id = directories::directory_id(&blake3::hash(relative.as_bytes()).to_string())?;
    if dir.metadata().map_err(message)?.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 == 0 {
        return convert(handle, &id);
    }
    let (old, state) = Protected::open(&path, CF_OPEN_FILE_FLAG_NONE)?.details()?;
    if old[..32] != id[..32] {
        return Err("文件夹标识不匹配".into());
    }
    if old != id {
        // A local directory rename keeps the old path-bound identity on NTFS.
        unsafe {
            CfUpdatePlaceholder(
                handle,
                None,
                Some(id.as_ptr().cast()),
                id.len() as u32,
                None,
                CF_UPDATE_FLAG_MARK_IN_SYNC,
                None,
                None,
            )
        }
        .map_err(message)?;
        return Ok(());
    }
    if state.InSyncState != CF_IN_SYNC_STATE_IN_SYNC {
        unsafe {
            CfSetInSyncState(
                handle,
                CF_IN_SYNC_STATE_IN_SYNC,
                CF_SET_IN_SYNC_FLAG_NONE,
                None,
            )
        }
        .map_err(message)?;
    }
    Ok(())
}

pub(super) fn mark_verified(
    path: &Path,
    entry: &FileStatus,
    id: &Identity,
    placeholder: bool,
) -> Result<()> {
    if path.canonicalize().map_err(message)? != path {
        return Err("文件路径已改变".into());
    }
    // Deny new writers and replacements from verification through marking.
    let mut file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .share_mode(FILE_SHARE_READ.0)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0)
        .open(path)
        .map_err(message)?;
    let meta = file.metadata().map_err(message)?;
    if !meta.is_file()
        || meta.len() != entry.size
        || meta.file_attributes() & FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS.0 != 0
        || (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0) != placeholder
    {
        return Ok(());
    }
    let mut hash = blake3::Hasher::new();
    hash.update_reader(&mut file).map_err(message)?;
    if hash.finalize().as_bytes()[..] != id[32..] {
        return Ok(());
    }
    let handle = HANDLE(file.as_raw_handle());
    if placeholder {
        let info = CF_FS_METADATA {
            FileSize: meta.len() as i64,
            ..Default::default()
        };
        unsafe {
            CfUpdatePlaceholder(
                handle,
                Some(&info),
                Some(id.as_ptr().cast()),
                id.len() as u32,
                None,
                CF_UPDATE_FLAG_MARK_IN_SYNC,
                None,
                None,
            )
        }
        .map_err(message)?;
    } else {
        convert(handle, id)?;
    }
    if entry.pinned {
        pin(handle, CF_PIN_STATE_PINNED)?;
    }
    Ok(())
}

impl Connection {
    // Only advance the Explorer edit baseline for a verified, clean identity.
    pub(super) fn sync_pin(
        &self,
        repo: &Repository,
        path: &Path,
        file: &FileStatus,
        id: &Identity,
        previous: Option<bool>,
    ) -> Result<bool> {
        let meta = fs::symlink_metadata(path).map_err(message)?;
        if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 == 0 {
            return Ok(false);
        }
        let h = Protected::open(path, CF_OPEN_FILE_FLAG_NONE)?;
        let (actual, state) = h.details()?;
        if actual != *id
            || state.InSyncState != CF_IN_SYNC_STATE_IN_SYNC
            || state.ModifiedDataSize != 0
        {
            return Ok(false);
        }
        let record_pin = |value| {
            if let Some(snapshot) = self.ctx.files.lock().unwrap().get_mut(id) {
                Arc::make_mut(snapshot).pinned = value;
            }
        };
        let pinned = state.PinState == CF_PIN_STATE_PINNED;
        if state.PinState == CF_PIN_STATE_UNPINNED {
            // A full replica must reject Explorer dehydration, including
            // partial placeholders during a transition from selective mode.
            if repo.folder.sync_mode().map_err(message)? == rustsync::SyncMode::Full {
                pin(
                    h.0,
                    if file.pinned {
                        CF_PIN_STATE_PINNED
                    } else {
                        CF_PIN_STATE_UNSPECIFIED
                    },
                )?;
                return Err("全量同步不能释放本机副本".into());
            }
            drop(h);
            // Windows only requests release. Reuse the same last-copy and
            // concurrent-edit checks as an explicit release from RustSync.
            if file.local || meta.file_attributes() & FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS.0 == 0 {
                if let Err(e) = self.ctx.runtime.block_on(repo.folder.release(&file.path)) {
                    let current = Protected::open(path, CF_OPEN_FILE_FLAG_NONE)?;
                    if current.details()?.0 == actual {
                        pin(
                            current.0,
                            if file.pinned {
                                CF_PIN_STATE_PINNED
                            } else {
                                CF_PIN_STATE_UNSPECIFIED
                            },
                        )?;
                    }
                    return Err(message(e));
                }
                project(&self.ctx, &self.root, file, id, false)?;
            } else {
                let current = Protected::open(path, CF_OPEN_FILE_FLAG_EXCLUSIVE)?;
                let (now, flags) = current.inspect()?;
                if now != actual || flags.PinState != CF_PIN_STATE_UNPINNED {
                    return Err("释放期间文件状态已改变".into());
                }
                if flags.OnDiskDataSize > 0 {
                    unsafe {
                        CfDehydratePlaceholder(current.0, 0, -1, CF_DEHYDRATE_FLAG_NONE, None)
                    }
                    .map_err(message)?;
                }
                pin(current.0, CF_PIN_STATE_UNSPECIFIED)?;
            }
            repo.folder
                .set_policy(&file.path, Availability::Online)
                .map_err(message)?;
            record_pin(false);
            repo.folder
                .clear_cloud_range(&file.content_hash)
                .map_err(message)?;
        } else if pinned != file.pinned {
            if previous == Some(pinned) || (previous.is_none() && file.pinned) {
                pin(
                    h.0,
                    if file.pinned {
                        CF_PIN_STATE_PINNED
                    } else {
                        CF_PIN_STATE_UNSPECIFIED
                    },
                )?;
            } else {
                repo.folder
                    .set_policy(
                        &file.path,
                        if pinned {
                            Availability::Pinned
                        } else {
                            Availability::Offline
                        },
                    )
                    .map_err(message)?;
                record_pin(pinned);
            }
        }
        Ok(true)
    }
}
