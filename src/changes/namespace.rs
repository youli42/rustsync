//! Resolve concurrent file/directory claims before the per-path winner hides
//! one of them. Only a replica with the file can safely publish its new name.
use super::{Change, View, covers};
use std::collections::{BTreeMap, BTreeSet};

pub(crate) struct FileCollision {
    pub path: String,
    pub revision: [u8; 32],
    pub directory: String,
}

fn ancestors(path: &str) -> impl Iterator<Item = &str> {
    path.match_indices('/').map(|(i, _)| &path[..i])
}

fn directories(edit: &Change) -> impl Iterator<Item = &str> {
    ancestors(&edit.path).chain(edit.directory.then_some(edit.path.as_str()))
}

impl View {
    // At most three peers contribute to one poll. Keep just their concurrent
    // heads per changed path, independent of which peer replied first. A
    // completed repair must supersede the old file even in the same batch.
    fn type_conflicts(&self, edits: &[Change]) -> BTreeMap<String, String> {
        let mut incoming = BTreeMap::<&str, Vec<&Change>>::new();
        for edit in edits {
            if self
                .seen
                .get(&edit.path)
                .is_some_and(|seen| covers(seen, &edit.clock))
            {
                continue;
            }
            let heads = incoming.entry(&edit.path).or_default();
            if heads.iter().any(|old| covers(&old.clock, &edit.clock)) {
                continue;
            }
            heads.retain(|old| !covers(&edit.clock, &old.clock));
            heads.push(edit);
        }
        let mut dirs = BTreeMap::new();
        let mut files = BTreeSet::new();
        for head in incoming
            .values()
            .flatten()
            .filter(|e| e.directory || e.file.is_some())
        {
            if head.file.is_some() {
                files.insert(head.path.to_lowercase());
            }
            for dir in directories(head) {
                dirs.insert(dir.to_lowercase(), dir);
            }
        }
        let mut mixed = BTreeMap::new();
        if files.is_empty() && dirs.is_empty() {
            return mixed;
        }
        for (name, dir) in &dirs {
            if files.contains(name) {
                mixed.insert(name.clone(), (*dir).to_owned());
            }
        }
        // Compare only against incoming claims. Include implicit parents from
        // file-only peers. An ordered type replacement is not a conflict.
        for old in self
            .pending
            .values()
            .filter(|e| e.directory || e.file.is_some())
        {
            if incoming
                .get(old.path.as_str())
                .is_some_and(|heads| heads.iter().any(|e| covers(&e.clock, &old.clock)))
            {
                continue;
            }
            if old.file.is_some() && !dirs.is_empty() {
                let name = old.path.to_lowercase();
                if let Some(dir) = dirs.get(&name) {
                    mixed.insert(name, (*dir).to_owned());
                }
            }
            if !files.is_empty() {
                for dir in directories(old) {
                    let name = dir.to_lowercase();
                    if files.contains(&name) {
                        mixed.insert(name, dir.to_owned());
                    }
                }
            }
        }
        mixed
    }

    /// Leave the unresolved events out of *both* pending and seen. They will
    /// be offered again on the next poll, even after a restart. Other paths
    /// can commit now. Called only for authenticated repository pulls.
    pub(crate) fn defer_type_conflicts(&self, edits: &mut Vec<Change>) -> Vec<FileCollision> {
        if edits.is_empty() {
            return Vec::new();
        }
        let mixed = self.type_conflicts(edits);
        if mixed.is_empty() {
            return Vec::new();
        }
        let mut moves = Vec::new();
        let mut blocked = BTreeSet::new();
        for edit in self.pending.values().filter(|e| e.file.is_some()) {
            let name = edit.path.to_lowercase();
            if let Some(directory) = mixed.get(&name) {
                moves.push(FileCollision {
                    path: edit.path.clone(),
                    revision: edit.fingerprint(),
                    directory: directory.clone(),
                });
                blocked.insert(name);
            }
        }
        // File side waits to install the subtree. Directory side keeps its
        // tree and waits for the other side's verified rename.
        let defer = |edit: &Change| {
            let name = edit.path.to_lowercase();
            (edit.file.is_some() && mixed.contains_key(&name))
                || blocked.contains(&name)
                || ancestors(&name).any(|p| blocked.contains(p))
        };
        // A move may have brought a file into the conflicting subtree. Keep
        // the old signed path until the new one can be merged too.
        let moved: BTreeSet<_> = edits
            .iter()
            .filter(|e| e.file.is_some() && defer(e))
            .map(Change::identity)
            .collect();
        let mut sources = BTreeSet::new();
        for old in self
            .pending
            .values()
            .filter(|e| e.file.is_some() && moved.contains(&e.identity()))
        {
            sources.insert(old.path.as_str());
            sources.extend(ancestors(&old.path));
        }
        edits.retain(|e| {
            !defer(e) && (e.file.is_some() || e.directory || !sources.contains(e.path.as_str()))
        });
        moves
    }
}
