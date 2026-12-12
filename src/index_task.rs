//! Short lived progress records. Dropping the guard also removes cancelled and failed jobs.
use serde::Serialize;
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::{
        LazyLock, Mutex,
        atomic::{AtomicU64, Ordering},
    },
};

#[derive(Clone, Serialize)]
pub struct IndexProgress {
    pub directory: PathBuf,
    pub phase: &'static str,
    pub done: usize,
    pub total: usize,
}

static NEXT: AtomicU64 = AtomicU64::new(1);
static ACTIVE: LazyLock<Mutex<BTreeMap<u64, IndexProgress>>> = LazyLock::new(Mutex::default);

pub(crate) fn snapshot() -> Vec<IndexProgress> {
    ACTIVE.lock().unwrap().values().cloned().collect()
}

pub(crate) struct Task(u64);

impl Task {
    pub fn new(state: &Path, phase: &'static str, total: usize) -> Self {
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        ACTIVE.lock().unwrap().insert(
            id,
            IndexProgress {
                directory: state.parent().unwrap_or(state).to_owned(),
                phase,
                done: 0,
                total,
            },
        );
        Self(id)
    }

    pub fn advance(&self, count: usize) {
        if let Some(job) = ACTIVE.lock().unwrap().get_mut(&self.0) {
            job.done += count;
        }
    }
}

impl Drop for Task {
    fn drop(&mut self) {
        ACTIVE.lock().unwrap().remove(&self.0);
    }
}
