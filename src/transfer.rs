use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
};

use crate::catalog::FileEntry;
use iroh::EndpointId;
use serde::Serialize;

#[derive(Clone, Serialize)]
pub struct ActiveTransfer {
    pub id: u64,
    pub folder_id: String,
    pub hash: String,
    pub bytes: u64,
    pub peer: String,
    pub path: String,
    pub upload: bool,
    pub size: u64,
    pub processed: u64,
}

#[derive(Clone, Copy, Default, Serialize)]
pub struct PeerBytes {
    received: u64,
    sent: u64,
}

#[derive(Serialize)]
pub struct TransferSnapshot {
    pub network: crate::NetworkStatus,
    pub index_tasks: Vec<crate::IndexProgress>,
    pub synced_bytes: u64,
    pub received_bytes: u64,
    pub sent_bytes: u64,
    pub active: Vec<ActiveTransfer>,
    pub peers: BTreeMap<String, PeerBytes>,
}

#[derive(Default)]
struct State {
    next_id: u64,
    peers: BTreeMap<EndpointId, PeerBytes>,
    synced_bytes: u64,
    received_bytes: u64,
    sent_bytes: u64,
    active: BTreeMap<u64, ActiveTransfer>,
}

#[derive(Clone, Default)]
pub(crate) struct Transfers(Arc<Mutex<State>>);

impl Transfers {
    pub fn offset(&self, key: &std::path::Path) -> u64 {
        key.with_extension("partial")
            .symlink_metadata()
            .ok()
            .filter(|m| m.is_file())
            .map_or(0, |m| m.len())
    }
    pub fn take_partial(&self, key: &std::path::Path) -> Option<tempfile::NamedTempFile> {
        let path = key.with_extension("partial");
        if !path.symlink_metadata().ok()?.is_file() {
            return None;
        }
        let slot = tempfile::NamedTempFile::new_in(key.parent()?)
            .ok()?
            .into_temp_path();
        std::fs::rename(path, &slot).ok()?;
        // Never append through a user-replaced hard link in a shared directory.
        let mut source = std::fs::File::open(&slot).ok()?;
        let mut output = tempfile::NamedTempFile::new_in(key.parent()?).ok()?;
        std::io::copy(&mut source, output.as_file_mut()).ok()?;
        Some(output)
    }

    pub fn snapshot(&self, network: crate::NetworkStatus) -> TransferSnapshot {
        let state = self.0.lock().unwrap();
        TransferSnapshot {
            network,
            index_tasks: crate::index_task::snapshot(),
            synced_bytes: state.synced_bytes,
            received_bytes: state.received_bytes,
            sent_bytes: state.sent_bytes,
            peers: state
                .peers
                .iter()
                .map(|(id, totals)| (id.to_string(), *totals))
                .collect(),
            active: state.active.values().cloned().collect(),
        }
    }

    pub fn start(
        &self,
        folder_id: &str,
        peer: EndpointId,
        entry: &FileEntry,
        upload: bool,
    ) -> Transfer {
        let mut state = self.0.lock().unwrap();
        let id = state.next_id;
        state.next_id += 1;
        state.active.insert(
            id,
            ActiveTransfer {
                id,
                folder_id: folder_id.to_owned(),
                hash: entry.hash.clone(),
                bytes: 0,
                peer: peer.to_string(),
                path: entry.path.clone(),
                upload,
                size: entry.size,
                processed: 0,
            },
        );
        Transfer {
            transfers: self.clone(),
            peer,
            id,
            upload,
        }
    }
}

pub(crate) struct Transfer {
    transfers: Transfers,
    peer: EndpointId,
    id: u64,
    upload: bool,
}

impl Transfer {
    pub fn checkpoint(&self, key: std::path::PathBuf, file: tempfile::NamedTempFile) {
        if self.upload {
            return;
        }
        let Some(cache) = key.parent() else { return };
        if file.as_file().sync_all().is_err()
            || file.persist(key.with_extension("partial")).is_err()
        {
            return;
        }
        let Ok(entries) = cache.read_dir() else {
            return;
        };
        let mut checkpoints: Vec<_> = entries
            .flatten()
            .filter_map(|entry| {
                let path = entry.path();
                if path.extension()? != "partial"
                    || crate::catalog::validate_hash(path.file_stem()?.to_str()?).is_err()
                    || !entry.file_type().ok()?.is_file()
                {
                    return None;
                }
                Some((entry.metadata().ok()?.modified().ok()?, path))
            })
            .collect();
        checkpoints.sort_unstable_by(|a, b| b.cmp(a));
        for (_, old) in checkpoints.into_iter().skip(8) {
            let _ = std::fs::remove_file(old);
        }
    }

    pub fn progress(&self, processed: usize, transferred: usize) {
        let mut state = self.transfers.0.lock().unwrap();
        if let Some(item) = state.active.get_mut(&self.id) {
            item.bytes = item.bytes.saturating_add(transferred as u64);
            item.processed = item
                .processed
                .saturating_add(processed as u64)
                .min(item.size);
        }
        // Persist per-peer totals across samples, including short finished transfers.
        let totals = state.peers.entry(self.peer).or_default();
        let peer_bytes = if self.upload {
            &mut totals.sent
        } else {
            &mut totals.received
        };
        *peer_bytes = peer_bytes.saturating_add(transferred as u64);
        let bytes = if self.upload {
            &mut state.sent_bytes
        } else {
            &mut state.received_bytes
        };
        *bytes = bytes.saturating_add(transferred as u64);
    }

    pub fn bytes(&self) -> u64 {
        self.transfers
            .0
            .lock()
            .unwrap()
            .active
            .get(&self.id)
            .map_or(0, |t| t.bytes)
    }

    pub fn complete_sent_part(self) {
        let mut state = self.transfers.0.lock().unwrap();
        if let Some(item) = state.active.remove(&self.id) {
            state.synced_bytes = state.synced_bytes.saturating_add(item.bytes);
        }
    }

    pub fn complete(self) {
        let mut state = self.transfers.0.lock().unwrap();
        if let Some(item) = state.active.remove(&self.id) {
            state.synced_bytes = state.synced_bytes.saturating_add(item.size);
        }
    }
}

impl Drop for Transfer {
    fn drop(&mut self) {
        self.transfers.0.lock().unwrap().active.remove(&self.id);
    }
}

// Scoped to a single folder. Keep stopped paths out of periodic sync until the
// user explicitly requests them again, without changing their storage policy.
#[derive(Default)]
pub(crate) struct Downloads(Mutex<DownloadState>);

#[derive(Default)]
struct DownloadState {
    active: BTreeMap<String, tokio::sync::oneshot::Sender<()>>,
    paused: std::collections::BTreeSet<String>,
}

pub(crate) struct Download<'a> {
    owner: &'a Downloads,
    path: &'a str,
    stop: tokio::sync::oneshot::Receiver<()>,
}

impl Downloads {
    pub fn begin<'a>(&'a self, path: &'a str, manual: bool) -> Option<Download<'a>> {
        let mut state = self.0.lock().unwrap();
        if state.active.contains_key(path) || (!manual && state.paused.contains(path)) {
            return None;
        }
        state.paused.remove(path);
        let (sender, stop) = tokio::sync::oneshot::channel();
        state.active.insert(path.to_owned(), sender);
        Some(Download {
            owner: self,
            path,
            stop,
        })
    }

    pub fn defer(&self, path: &str) {
        let mut state = self.0.lock().unwrap();
        // A policy change while a fetch is already running must not leave a
        // permanent pause behind after it finishes.
        if !state.active.contains_key(path) {
            state.paused.insert(path.to_owned());
        }
    }

    pub fn cancel(&self, path: &str, queued: bool) -> bool {
        let mut state = self.0.lock().unwrap();
        if let Some(sender) = state.active.remove(path) {
            let _ = sender.send(());
        } else if !queued {
            return false;
        }
        state.paused.insert(path.to_owned());
        true
    }
}

impl Download<'_> {
    // Dropping the complete fetch future also stops delta fallback and retries
    // against other peers. Never interrupt the atomic file install afterwards.
    pub async fn fetch<T>(
        mut self,
        work: impl Future<Output = anyhow::Result<T>>,
    ) -> anyhow::Result<Option<T>> {
        let result = tokio::select! {
            biased;
            _ = &mut self.stop => return Ok(None),
            result = work => result,
        };
        let mut state = self.owner.0.lock().unwrap();
        if self.stop.try_recv().is_ok() {
            return Ok(None);
        }
        state.active.remove(self.path);
        result.map(Some)
    }
}

impl Drop for Download<'_> {
    fn drop(&mut self) {
        let mut state = self.owner.0.lock().unwrap();
        // Only an unfinished receiver can still own this path. A cancelled
        // task may have been replaced by a new manual request already.
        if matches!(
            self.stop.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Empty)
        ) {
            state.active.remove(self.path);
        }
    }
}

#[cfg(test)]
mod download_tests {
    use super::Downloads;

    #[tokio::test]
    async fn deferring_an_active_fetch_does_not_block_a_future_version() {
        let downloads = Downloads::default();
        let fetch = downloads.begin("doc", true).unwrap();
        downloads.defer("doc");
        assert_eq!(fetch.fetch(async { Ok(1) }).await.unwrap(), Some(1));
        assert!(downloads.begin("doc", false).is_some());
        downloads.defer("queued");
        assert!(downloads.begin("queued", false).is_none());
        assert!(downloads.begin("queued", true).is_some());
    }

    #[tokio::test]
    async fn cancelling_one_fetch_drops_work_and_does_not_cancel_its_replacement() {
        let downloads = Downloads::default();
        let other = Downloads::default();
        let job = downloads.begin("x", true).unwrap();
        let mut running = std::pin::pin!(job.fetch(std::future::pending::<anyhow::Result<u64>>()));
        tokio::select! {
            biased;
            _ = &mut running => panic!("pending task finished"),
            _ = tokio::task::yield_now() => {}
        }
        assert!(downloads.cancel("x", false));
        assert!(downloads.begin("x", false).is_none());
        assert!(other.begin("x", false).is_some());
        let retry = downloads.begin("x", true).unwrap();
        assert!(running.await.unwrap().is_none());
        assert!(downloads.begin("x", false).is_none());
        assert_eq!(retry.fetch(async { Ok(42) }).await.unwrap(), Some(42));
        assert!(!downloads.cancel("x", false));
        assert!(downloads.cancel("waiting", true));
        assert!(downloads.begin("waiting", false).is_none());
        assert!(downloads.begin("waiting", true).is_some());
    }
}
