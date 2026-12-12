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

#[derive(Serialize)]
pub struct TransferSnapshot {
    pub synced_bytes: u64,
    pub received_bytes: u64,
    pub sent_bytes: u64,
    pub active: Vec<ActiveTransfer>,
}

#[derive(Default)]
struct State {
    next_id: u64,
    synced_bytes: u64,
    received_bytes: u64,
    sent_bytes: u64,
    active: BTreeMap<u64, ActiveTransfer>,
}

#[derive(Clone, Default)]
pub(crate) struct Transfers(Arc<Mutex<State>>);

impl Transfers {
    pub fn snapshot(&self) -> TransferSnapshot {
        let state = self.0.lock().unwrap();
        TransferSnapshot {
            synced_bytes: state.synced_bytes,
            received_bytes: state.received_bytes,
            sent_bytes: state.sent_bytes,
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
            id,
            upload,
        }
    }
}

pub(crate) struct Transfer {
    transfers: Transfers,
    id: u64,
    upload: bool,
}

impl Transfer {
    pub fn progress(&self, processed: usize, transferred: usize) {
        let mut state = self.transfers.0.lock().unwrap();
        if let Some(item) = state.active.get_mut(&self.id) {
            item.bytes = item.bytes.saturating_add(transferred as u64);
            item.processed = item
                .processed
                .saturating_add(processed as u64)
                .min(item.size);
        }
        let bytes = if self.upload {
            &mut state.sent_bytes
        } else {
            &mut state.received_bytes
        };
        *bytes = bytes.saturating_add(transferred as u64);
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
