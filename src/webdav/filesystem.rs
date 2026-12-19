//! Read-only DAV adapter. All writes go through a single checked RS3 operation.
use super::*;
use crate::FolderReplica;
use crate::folder::resources::Entry;
use dav_server::{davpath::DavPath, fs::*};
use std::{io::SeekFrom, time::SystemTime};
use tokio::io::{AsyncReadExt, AsyncSeekExt};

pub(super) struct Snapshot<H> {
    pub host: Arc<H>,
    pub login: Login,
    pub lazy: bool,
    pub entries: BTreeMap<String, Entry>,
    pub _permit: tokio::sync::OwnedSemaphorePermit,
}

#[derive(Clone, Debug)]
struct Node(String, Entry);

impl DavMetaData for Node {
    fn len(&self) -> u64 {
        self.1.size
    }
    fn is_dir(&self) -> bool {
        self.1.hash.is_none()
    }
    fn is_symlink(&self) -> bool {
        false
    }
    fn modified(&self) -> FsResult<SystemTime> {
        self.1.modified.ok_or(FsError::NotImplemented)
    }
    fn etag(&self) -> Option<String> {
        Some(self.1.tag.clone())
    }
}

impl DavDirEntry for Node {
    fn name(&self) -> Vec<u8> {
        self.0.as_bytes().to_vec()
    }
    fn metadata(&self) -> FsFuture<'_, Box<dyn DavMetaData>> {
        Box::pin(async move { Ok(Box::new(self.clone()) as Box<dyn DavMetaData>) })
    }
}

fn path_of(path: &DavPath) -> FsResult<&str> {
    std::str::from_utf8(path.as_bytes())
        .map(|s| s.trim_matches('/'))
        .map_err(|_| FsError::Forbidden)
}

pub(super) struct Files<H>(pub Arc<Snapshot<H>>);
impl<H> Clone for Files<H> {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}
impl<H> std::ops::Deref for Files<H> {
    type Target = Snapshot<H>;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}
impl<H: Host> DavFileSystem for Files<H> {
    fn open<'a>(&'a self, path: &'a DavPath, _: OpenOptions) -> FsFuture<'a, Box<dyn DavFile>> {
        Box::pin(async move {
            let path = path_of(path)?;
            let entry = self.entries.get(path).ok_or(FsError::NotFound)?;
            let hash = entry.hash.as_deref().ok_or(FsError::Forbidden)?;
            let full = self.login.full_path(path);
            let file = if self.lazy {
                None
            } else {
                Some(staged(self.host.folder(), &full, hash, 0).await?)
            };
            Ok(Box::new(Reader {
                file,
                offset: 0,
                node: Node(path.to_owned(), entry.clone()),
                snapshot: self.0.clone(),
            }) as Box<dyn DavFile>)
        })
    }
    fn metadata<'a>(&'a self, path: &'a DavPath) -> FsFuture<'a, Box<dyn DavMetaData>> {
        Box::pin(async move {
            let path = path_of(path)?;
            let entry = self.entries.get(path).ok_or(FsError::NotFound)?;
            Ok(Box::new(Node(path.to_owned(), entry.clone())) as Box<dyn DavMetaData>)
        })
    }
    fn symlink_metadata<'a>(&'a self, path: &'a DavPath) -> FsFuture<'a, Box<dyn DavMetaData>> {
        DavFileSystem::metadata(self, path)
    }
    fn read_dir<'a>(
        &'a self,
        path: &'a DavPath,
        _: ReadDirMeta,
    ) -> FsFuture<'a, FsStream<Box<dyn DavDirEntry>>> {
        Box::pin(async move {
            let parent = path_of(path)?;
            let mut children = Vec::new();
            for (path, entry) in &self.entries {
                let (dir, name) = path.rsplit_once('/').unwrap_or(("", path));
                if !name.is_empty() && dir == parent {
                    children.push(Ok(
                        Box::new(Node(name.to_owned(), entry.clone())) as Box<dyn DavDirEntry>
                    ));
                }
            }
            Ok(Box::pin(tokio_stream::iter(children)) as FsStream<Box<dyn DavDirEntry>>)
        })
    }
}

async fn staged(
    folder: &FolderReplica,
    path: &str,
    hash: &str,
    offset: u64,
) -> FsResult<tokio::fs::File> {
    let file = folder
        .stage_edit(path, hash)
        .await
        .map_err(|_| FsError::GeneralFailure)?;
    let mut file = tokio::fs::File::from_std(file);
    file.seek(SeekFrom::Start(offset))
        .await
        .map_err(|_| FsError::GeneralFailure)?;
    Ok(file)
}

struct Reader<H> {
    file: Option<tokio::fs::File>,
    offset: u64,
    node: Node,
    snapshot: Arc<Snapshot<H>>,
}
impl<H> std::fmt::Debug for Reader<H> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("WebDAV reader")
    }
}
impl<H: Host> DavFile for Reader<H> {
    fn metadata(&mut self) -> FsFuture<'_, Box<dyn DavMetaData>> {
        self.node.metadata()
    }
    fn write_buf(&mut self, _: Box<dyn bytes::Buf + Send>) -> FsFuture<'_, ()> {
        Box::pin(async { Err(FsError::Forbidden) })
    }
    fn write_bytes(&mut self, _: bytes::Bytes) -> FsFuture<'_, ()> {
        Box::pin(async { Err(FsError::Forbidden) })
    }
    fn read_bytes(&mut self, count: usize) -> FsFuture<'_, bytes::Bytes> {
        Box::pin(async move {
            if !self.snapshot.login.valid() {
                return Err(FsError::Forbidden);
            }
            let len = self
                .node
                .1
                .size
                .saturating_sub(self.offset)
                .min(count as u64) as usize;
            if len == 0 {
                return Ok(bytes::Bytes::new());
            }
            if self.file.is_none() {
                let folder = self.snapshot.host.folder();
                let path = self.snapshot.login.full_path(&self.node.0);
                let hash = self.node.1.hash.as_deref().ok_or(FsError::Forbidden)?;
                // Read authenticated packed blocks or peer windows for ranges.
                if let Some(bytes) = folder
                    .cloud_range(&path, hash, self.offset, len)
                    .await
                    .map_err(|_| FsError::GeneralFailure)?
                {
                    self.offset += bytes.len() as u64;
                    return Ok(bytes.into());
                }
                self.file = Some(staged(folder, &path, hash, self.offset).await?);
            }
            let mut bytes = vec![0; len];
            let n = self
                .file
                .as_mut()
                .unwrap()
                .read(&mut bytes)
                .await
                .map_err(|_| FsError::GeneralFailure)?;
            bytes.truncate(n);
            self.offset += n as u64;
            Ok(bytes.into())
        })
    }
    fn seek(&mut self, pos: SeekFrom) -> FsFuture<'_, u64> {
        Box::pin(async move {
            self.offset = if let Some(file) = self.file.as_mut() {
                file.seek(pos).await.map_err(|_| FsError::GeneralFailure)?
            } else {
                match pos {
                    SeekFrom::Start(n) => Some(n),
                    SeekFrom::End(n) => self.node.1.size.checked_add_signed(n),
                    SeekFrom::Current(n) => self.offset.checked_add_signed(n),
                }
                .ok_or(FsError::GeneralFailure)?
            };
            Ok(self.offset)
        })
    }
    fn flush(&mut self) -> FsFuture<'_, ()> {
        Box::pin(async { Ok(()) })
    }
}
