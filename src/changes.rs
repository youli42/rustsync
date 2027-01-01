//! Member-authored updates are separate from the immutable signed base directory.
use crate::{
    catalog::{FileEntry, validate_hash, validate_path},
    peer::{ShareId, Ticket},
};
use anyhow::{Context, Result, ensure};
use iroh::{EndpointId, SecretKey, Signature};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

mod namespace;
pub(crate) use namespace::FileCollision;

pub(crate) type Clock = BTreeMap<EndpointId, u64>;

// Optional, separately signed ancestry keeps the existing RS3 event format
// verifiable by older peers. Losing this hint must never authorize a deletion.
#[derive(Clone, Serialize, Deserialize)]
struct Lineage {
    id: [u8; 32],
    signature: Signature,
}

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct Change {
    ticket: Ticket,
    pub path: String,
    pub base: Option<String>,
    pub file: Option<FileEntry>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub directory: bool,
    revision: i64,
    pub(crate) clock: Clock,
    signature: Signature,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    lineage: Option<Lineage>,
}

impl Change {
    pub fn identity(&self) -> [u8; 32] {
        self.lineage
            .as_ref()
            .map_or_else(|| self.fingerprint(), |l| l.id)
    }

    fn binding(&self, id: &[u8; 32]) -> Vec<u8> {
        [b"rustsync/lineage/1".as_slice(), &self.fingerprint(), id].concat()
    }

    pub fn inherit(&mut self, key: &SecretKey, previous: &Self) {
        let id = previous.identity();
        self.lineage = Some(Lineage {
            id,
            signature: key.sign(&self.binding(&id)),
        });
    }

    pub fn fingerprint(&self) -> [u8; 32] {
        *blake3::hash(&self.signature.to_bytes()).as_bytes()
    }

    pub(crate) fn version_tag(&self) -> String {
        blake3::Hash::from_bytes(self.fingerprint()).to_string()
    }

    pub fn needs_upload(&self) -> bool {
        self.revision > 0
    }

    fn payload(&self) -> Result<Vec<u8>> {
        Ok(serde_json::to_vec(&(
            if self.directory {
                "rustsync/directory/1"
            } else {
                "rustsync/change/1"
            },
            self.ticket.share,
            self.ticket.member,
            &self.path,
            &self.base,
            &self.file,
            self.revision,
            &self.clock,
        ))?)
    }
    pub fn verify(&self, origin: EndpointId, share: ShareId) -> Result<()> {
        self.ticket.verify(origin, share, self.ticket.member)?;
        validate_path(&self.path)?;
        ensure!(
            !self.directory || (self.file.is_none() && origin.as_bytes() == &share),
            "invalid directory change"
        );
        if let Some(hash) = &self.base {
            validate_hash(hash)?;
        }
        if let Some(file) = &self.file {
            file.validate()?;
            ensure!(file.path == self.path, "change path mismatch");
        }
        if origin.as_bytes() == &share {
            ensure!(
                self.revision == 0 && self.base.is_none(),
                "unexpected publisher base"
            );
        } else {
            ensure!(self.revision > 0, "invalid base revision");
        }
        ensure!(
            self.clock.len() <= crate::peer::MAX_ROUTES
                && self.clock.contains_key(&self.ticket.member)
                && self.clock.values().all(|n| *n > 0 && *n < i64::MAX as u64),
            "invalid version vector"
        );
        self.ticket
            .member
            .verify(&self.payload()?, &self.signature)?;
        if let Some(lineage) = &self.lineage {
            ensure!(
                self.file.is_some() && self.revision == 0,
                "invalid file lineage"
            );
            self.ticket
                .member
                .verify(&self.binding(&lineage.id), &lineage.signature)?;
        }
        Ok(())
    }
    fn rank(&self) -> (i64, u128, bool, EndpointId, [u8; 32]) {
        (
            self.revision,
            self.clock.values().map(|&v| v as u128).sum(),
            // Two peers edited/deleted the same baseline independently.
            // A later, causally ordered deletion still has a larger clock.
            self.revision == 0 && (self.file.is_some() || self.directory),
            self.ticket.member,
            self.fingerprint(),
        )
    }
    fn hash(&self) -> Option<&str> {
        self.file.as_ref().map(|e| e.hash.as_str())
    }
}

fn covers(a: &Clock, b: &Clock) -> bool {
    b.iter().all(|(id, n)| a.get(id).is_some_and(|v| v >= n))
}

#[derive(Default, Serialize, Deserialize)]
pub(crate) struct View {
    pub pending: BTreeMap<String, Change>,
    // Only paths shadowed by a pending edit require a saved base entry.
    original: BTreeMap<String, Option<FileEntry>>,
    pub(crate) seen: BTreeMap<String, Clock>,
    pub offline: bool,
}

impl View {
    // Signatures bind path, file (or tombstone), clock, author and repository.
    // BTreeMap order makes the digest independent of arrival order.
    pub fn digest(&self) -> [u8; 32] {
        let mut hash = blake3::Hasher::new();
        for edit in self.pending.values() {
            hash.update(&edit.signature.to_bytes());
        }
        *hash.finalize().as_bytes()
    }

    pub fn base(&self, files: Vec<FileEntry>) -> Vec<FileEntry> {
        if self.original.is_empty() {
            return files;
        }
        let mut entries: BTreeMap<_, _> = files.into_iter().map(|e| (e.path.clone(), e)).collect();
        for (path, old) in &self.original {
            if let Some(entry) = old {
                entries.insert(path.clone(), entry.clone());
            } else {
                entries.remove(path);
            }
        }
        entries.into_values().collect()
    }

    pub fn sign(
        &self,
        key: &SecretKey,
        ticket: &Ticket,
        revision: i64,
        path: String,
        base: Option<String>,
        file: Option<FileEntry>,
    ) -> Result<Change> {
        ensure!(key.public() == ticket.member, "invalid local member");
        let mut clock = self.seen.get(&path).cloned().unwrap_or_default();
        let n = clock.entry(ticket.member).or_default();
        *n = n.checked_add(1).context("clock overflow")?;
        let mut change = Change {
            ticket: ticket.clone(),
            path,
            base,
            file,
            directory: false,
            revision,
            clock,
            signature: key.sign(b""),
            lineage: None,
        };
        change.signature = key.sign(&change.payload()?);
        Ok(change)
    }

    pub fn sign_directory(&self, key: &SecretKey, ticket: &Ticket, path: String) -> Result<Change> {
        let mut edit = self.sign(key, ticket, 0, path, None, None)?;
        edit.directory = true;
        edit.signature = key.sign(&edit.payload()?);
        Ok(edit)
    }

    // Hash the signed events, including empty directories and identical-byte
    // replacements. Implicit parents keep working with file-only peers.
    pub fn trees(&self) -> BTreeMap<String, String> {
        let mut nodes = BTreeMap::<&str, blake3::Hasher>::new();
        for edit in self
            .pending
            .values()
            .filter(|e| e.directory || e.file.is_some())
        {
            let path = edit.path.as_str();
            if edit.directory {
                nodes.entry(path).or_default().update(&edit.fingerprint());
            } else if let Some((parent, _)) = path.rsplit_once('/') {
                nodes.entry(parent).or_default().update(&edit.fingerprint());
            }
        }
        let mut trees = BTreeMap::new();
        while let Some((path, hash)) = nodes.pop_last() {
            let version = hash.finalize();
            if let Some((parent, _)) = path.rsplit_once('/') {
                nodes.entry(parent).or_default().update(version.as_bytes());
            }
            trees.insert(path.to_owned(), format!("dir:{}", version.to_hex()));
        }
        trees
    }

    // Merge by causality, breaking ties identically at every replica. A previously
    // observed event cannot resurrect a deleted file after a stale peer reconnects.
    pub fn merge(
        &mut self,
        base: &[FileEntry],
        revision: i64,
        changes: Vec<Change>,
    ) -> (Vec<FileEntry>, Vec<FileEntry>) {
        if self.pending.is_empty() && changes.is_empty() {
            return (base.to_vec(), Vec::new());
        }
        let mut conflicts = Vec::new();
        let mut files: BTreeMap<_, _> = base.iter().map(|e| (e.path.clone(), e.clone())).collect();
        for edit in changes {
            let path = &edit.path;
            if edit.revision > revision {
                continue;
            }
            let seen = self.seen.entry(path.clone()).or_default();
            if covers(seen, &edit.clock) {
                continue;
            }
            for (k, v) in &edit.clock {
                let n = seen.entry(*k).or_default();
                *n = (*n).max(*v);
            }
            if let Some(old) = self.pending.get(path) {
                if old.rank() >= edit.rank() {
                    continue;
                }
                if !covers(&edit.clock, &old.clock)
                    && old.hash() != edit.hash()
                    && let Some(file) = &old.file
                {
                    conflicts.push(file.clone());
                }
            }
            self.pending.insert(path.clone(), edit);
        }
        self.original.clear();
        self.pending.retain(|path, edit| {
            let current = files.get(path).map(|e| e.hash.as_str());
            // A path created and deleted entirely offline has no counterpart in
            // the base. Keep its tombstone across unrelated base revisions.
            if current == edit.hash()
                && revision > edit.revision
                && (edit.base.is_some() || edit.file.is_some())
            {
                return false;
            }
            if current != edit.base.as_deref() && current != edit.hash() {
                if let Some(file) = &edit.file {
                    conflicts.push(file.clone());
                }
                return false;
            }
            if revision != 0 {
                self.original.insert(path.clone(), files.remove(path));
            }
            if let Some(file) = &edit.file {
                files.insert(path.clone(), file.clone());
            }
            true
        });
        (files.into_values().collect(), conflicts)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn entry(data: &[u8]) -> FileEntry {
        FileEntry {
            path: "report".into(),
            hash: blake3::hash(data).to_hex().to_string(),
            size: data.len() as u64,
            preview_hash: None,
            times: None,
            scan: None,
        }
    }

    #[test]
    fn type_collision_waits_for_the_holder_and_ignores_replayed_files() -> Result<()> {
        let root = SecretKey::generate();
        let share = *root.public().as_bytes();
        let a = SecretKey::generate();
        let b = SecretKey::generate();
        let ta = Ticket::issue(&root, share, a.public())?;
        let tb = Ticket::issue(&root, share, b.public())?;
        let mut local = View::default();
        let file = local.sign(&a, &ta, 0, "report".into(), None, Some(entry(b"v1")))?;
        let dir = local.sign_directory(&b, &tb, "report".into())?;
        local.merge(&[], 0, vec![file.clone()]);
        let mut incoming = vec![dir.clone()];
        let moves = local.defer_type_conflicts(&mut incoming);
        assert_eq!(moves.len(), 1);
        assert_eq!(moves[0].revision, file.fingerprint());
        assert!(incoming.is_empty());
        // Another holder already resolved the collision. Neither a stale
        // member nor the order of the three replies should trigger a new move.
        let repair = local.sign_directory(&a, &ta, "report".into())?;
        for mut batch in [
            vec![dir.clone(), file.clone(), repair.clone()],
            vec![repair.clone(), file.clone(), dir.clone()],
        ] {
            let mut reopened: View = serde_json::from_slice(&serde_json::to_vec(&local)?)?;
            assert!(reopened.defer_type_conflicts(&mut batch).is_empty());
            reopened.merge(&[], 0, batch);
            assert!(reopened.pending["report"].directory);
            let mut replay = vec![file.clone()];
            assert!(reopened.defer_type_conflicts(&mut replay).is_empty());
            reopened.merge(&[], 0, replay);
            assert!(reopened.pending["report"].directory);
        }
        Ok(())
    }

    #[test]
    fn implicit_parent_collision_defers_the_corresponding_move_deletion() -> Result<()> {
        let root = SecretKey::generate();
        let share = *root.public().as_bytes();
        let a = SecretKey::generate();
        let b = SecretKey::generate();
        let ta = Ticket::issue(&root, share, a.public())?;
        let tb = Ticket::issue(&root, share, b.public())?;
        let mut view = View::default();
        let old = view.sign(&a, &ta, 0, "report".into(), None, Some(entry(b"v1")))?;
        let file = |path: &str| FileEntry {
            path: path.to_owned(),
            ..entry(b"v1")
        };
        let name = "Books";
        let parent = view.sign(&a, &ta, 0, name.into(), None, Some(file(name)))?;
        view.merge(&[], 0, vec![old.clone(), parent]);
        let deleted = view.sign(&b, &tb, 0, "report".into(), None, None)?;
        let mut child = view.sign(
            &b,
            &tb,
            0,
            "books/page".into(),
            None,
            Some(file("books/page")),
        )?;
        child.inherit(&b, &old);
        let other = view.sign(
            &b,
            &tb,
            0,
            "elsewhere".into(),
            None,
            Some(file("elsewhere")),
        )?;
        let mut batch = vec![deleted, child, other];
        let moves = view.defer_type_conflicts(&mut batch);
        assert_eq!(moves.len(), 1);
        assert_eq!(moves[0].path, name);
        assert_eq!(moves[0].directory, "books");
        assert_eq!(batch.len(), 1);
        assert_eq!(batch[0].path, "elsewhere");
        Ok(())
    }

    #[test]
    fn concurrent_edits_converge_then_deletion_survives_restart_and_replay() {
        let root = SecretKey::generate();
        let a = SecretKey::generate();
        let b = SecretKey::generate();
        let ta = Ticket::issue(&root, [7; 32], a.public()).unwrap();
        let tb = ta.delegate(&a, b.public()).unwrap();
        let first = View::default()
            .sign(&a, &ta, 1, "report".into(), None, Some(entry(b"A")))
            .unwrap();
        let second = View::default()
            .sign(&b, &tb, 1, "report".into(), None, Some(entry(b"B")))
            .unwrap();
        let mut left = View::default();
        let mut right = View::default();
        left.merge(&[], 1, vec![first.clone()]);
        right.merge(&[], 1, vec![second.clone()]);
        let (x, conflicts_a) = left.merge(&[], 1, vec![second.clone()]);
        let (y, conflicts_b) = right.merge(&[], 1, vec![first.clone()]);
        assert_eq!(x[0].hash, y[0].hash);
        assert_eq!(conflicts_a.len() + conflicts_b.len(), 1);
        let deletion = left.sign(&a, &ta, 1, "report".into(), None, None).unwrap();
        assert!(right.merge(&[], 1, vec![deletion]).0.is_empty());
        let mut reopened: View =
            serde_json::from_slice(&serde_json::to_vec(&right).unwrap()).unwrap();
        assert!(
            reopened
                .merge(&[], 2, vec![first.clone(), second])
                .0
                .is_empty()
        );
        let mut late = View::default();
        late.merge(&[], 1, vec![first]);
        assert!(
            late.merge(&[], 2, reopened.pending.into_values().collect())
                .0
                .is_empty()
        );
    }

    #[test]
    fn repository_events_have_no_publisher_revision_or_delegation_chain() {
        let key = SecretKey::generate();
        let share = *key.public().as_bytes();
        let mut view = View::default();
        let mut original = None;
        for n in 0..20 {
            let member = SecretKey::generate();
            let ticket = Ticket::issue(&key, share, member.public()).unwrap();
            assert!(!ticket.delegated());
            let invalid = view
                .sign(&member, &ticket, 42, "report".into(), None, None)
                .unwrap();
            assert!(invalid.verify(key.public(), share).is_err());
            let edit = view
                .sign(
                    &member,
                    &ticket,
                    0,
                    "report".into(),
                    None,
                    (n < 19).then(|| entry(&[n])),
                )
                .unwrap();
            edit.verify(key.public(), share).unwrap();
            original.get_or_insert_with(|| edit.clone());
            view.merge(&[], 0, vec![edit]);
        }
        let digest = view.digest();
        assert!(view.merge(&[], 0, vec![original.unwrap()]).0.is_empty());
        assert_eq!(view.digest(), digest);
    }

    #[test]
    fn directory_signatures_are_distinct_from_deletions_and_survive_replays() -> Result<()> {
        let key = SecretKey::generate();
        let share = *key.public().as_bytes();
        let member = SecretKey::generate();
        let ticket = Ticket::issue(&key, share, member.public())?;
        let mut view = View::default();
        let path = "parent/empty".to_string();
        let dir = view.sign_directory(&member, &ticket, path.clone())?;
        dir.verify(key.public(), share)?;
        let mut forged = dir.clone();
        forged.directory = false;
        assert!(forged.verify(key.public(), share).is_err());
        view.merge(&[], 0, vec![dir.clone()]);
        assert_eq!(view.trees().len(), 2);
        let deleted = view.sign(&member, &ticket, 0, path, None, None)?;
        let mut forged = deleted.clone();
        forged.directory = true;
        assert!(forged.verify(key.public(), share).is_err());
        view.merge(&[], 0, vec![deleted]);
        let mut restored: View = serde_json::from_slice(&serde_json::to_vec(&view)?)?;
        restored.merge(&[], 0, vec![dir]);
        assert!(restored.trees().is_empty());
        Ok(())
    }

    #[test]
    fn file_ancestry_is_bound_to_the_event_and_optional_for_legacy_peers() -> Result<()> {
        let root = SecretKey::generate();
        let share = *root.public().as_bytes();
        let author = SecretKey::generate();
        let ticket = Ticket::issue(&root, share, author.public())?;
        let mut view = View::default();
        let original = view.sign(
            &author,
            &ticket,
            0,
            "report".into(),
            None,
            Some(entry(b"one")),
        )?;
        view.merge(&[], 0, vec![original.clone()]);
        let mut next = view.sign(
            &author,
            &ticket,
            0,
            "report".into(),
            None,
            Some(entry(b"two")),
        )?;
        next.inherit(&author, &original);
        next.verify(root.public(), share)?;
        assert_eq!(next.identity(), original.identity());
        let mut legacy = next.clone();
        legacy.lineage = None;
        legacy.verify(root.public(), share)?;
        assert_eq!(legacy.fingerprint(), next.fingerprint());
        next.lineage.as_mut().unwrap().id[0] ^= 1;
        assert!(next.verify(root.public(), share).is_err());
        Ok(())
    }

    #[test]
    fn signed_events_bind_share_author_and_contents() {
        let root = SecretKey::generate();
        let a = SecretKey::generate();
        let b = SecretKey::generate();
        let ta = Ticket::issue(&root, [7; 32], a.public()).unwrap();
        let tb = ta.delegate(&a, b.public()).unwrap();
        let mut edit = View::default()
            .sign(&b, &tb, 1, "report".into(), None, Some(entry(b"test")))
            .unwrap();
        edit.verify(root.public(), [7; 32]).unwrap();
        assert!(edit.verify(root.public(), [9; 32]).is_err());
        assert!(edit.verify(a.public(), [7; 32]).is_err());
        edit.file = None;
        assert!(edit.verify(root.public(), [7; 32]).is_err());
        edit.ticket = ta;
        assert!(edit.verify(root.public(), [7; 32]).is_err());
    }
}
