//! Compare fingerprints of signed path updates before sending the updates.
//! A peer with the previous protocol ignores the optional hello flag.
use super::*;
use crate::changes::{Change, View};
use std::collections::HashSet;

type Fingerprint = [u8; 32];
const BUCKETS: usize = 256;
const BATCH: usize = 4096;

// Signatures bind the repository, device, path, clock and file or tombstone.
// Bucket by fingerprint, not by array position, so insertions don't shift
// subsequent pages. Both maps iterate in path order.
fn summary(view: &View) -> Vec<u8> {
    let mut buckets = vec![blake3::Hasher::new(); BUCKETS];
    for edit in view.pending.values() {
        let fp = edit.fingerprint();
        buckets[fp[0] as usize].update(&fp);
    }
    buckets
        .iter()
        .flat_map(|h| *h.finalize().as_bytes())
        .collect()
}

fn candidates(view: View, remote: &[u8]) -> Vec<Change> {
    let local = if remote.is_empty() {
        Vec::new()
    } else {
        summary(&view)
    };
    view.pending
        .into_values()
        .filter(|edit| {
            if remote.is_empty() {
                return true;
            }
            let i = edit.fingerprint()[0] as usize * 32;
            local[i..i + 32] != remote[i..i + 32]
        })
        .collect()
}

pub(super) async fn select(
    send: &mut SendStream,
    recv: &mut RecvStream,
    view: View,
) -> Result<Vec<Change>> {
    let grouped = view.pending.len() > BUCKETS;
    write_frame(
        send,
        &encode(&Response::CompareChanges { grouped }, RESPONSE_LIMIT)?,
    )
    .await?;
    let remote = if grouped {
        let data = read_payload_within(recv, BUCKETS * 32, INDEX_TIMEOUT).await?;
        ensure!(data.len() == BUCKETS * 32, "invalid change summary");
        data
    } else {
        Vec::new()
    };
    let edits = candidates(view, &remote);
    let mut wanted = Vec::new();
    for batch in edits.chunks(BATCH) {
        let fingerprints: Vec<_> = batch.iter().flat_map(Change::fingerprint).collect();
        write_frame(send, &fingerprints).await?;
        let mask = read_payload_within(recv, batch.len(), INDEX_TIMEOUT).await?;
        ensure!(
            mask.len() == batch.len() && mask.iter().all(|&n| n <= 1),
            "invalid change mask"
        );
        wanted.extend(
            batch
                .iter()
                .zip(mask)
                .filter(|(_, n)| *n == 1)
                .map(|(edit, _)| edit.clone()),
        );
    }
    write_frame(send, &[]).await?;
    Ok(wanted)
}

pub(super) async fn request_changes(conn: &Connection, view: &View) -> Result<RecvStream> {
    let (mut send, mut recv) = timeout(IO_TIMEOUT, conn.open_bi()).await??;
    write_frame(
        &mut send,
        &encode(&Request::RepositoryChanges(view.digest()), REQUEST_LIMIT)?,
    )
    .await?;
    match read_frame_within(&mut recv, RESPONSE_LIMIT, INDEX_TIMEOUT).await? {
        Response::Changes => (),
        Response::CompareChanges { grouped } => {
            if grouped {
                write_frame(&mut send, &summary(view)).await?;
            }
            let known: HashSet<Fingerprint> =
                view.pending.values().map(Change::fingerprint).collect();
            let mut count = 0;
            loop {
                let ids = read_payload_within(&mut recv, BATCH * 32, INDEX_TIMEOUT).await?;
                if ids.is_empty() {
                    break;
                }
                let (fingerprints, remainder) = ids.as_chunks::<32>();
                count += fingerprints.len();
                ensure!(
                    remainder.is_empty() && count <= INDEX_MAX_ENTRIES,
                    "invalid change fingerprint batch"
                );
                let mask: Vec<_> = fingerprints
                    .iter()
                    .map(|id| u8::from(!known.contains(id)))
                    .collect();
                write_frame(&mut send, &mask).await?;
            }
        }
        _ => bail!("peer did not return repository changes"),
    }
    send.finish()?;
    Ok(recv)
}

pub(super) async fn send_batches(mut send: SendStream, edits: &[Change]) -> Result<()> {
    for batch in edits.chunks(128) {
        write_frame(&mut send, &encode(&batch, RESPONSE_LIMIT)?).await?;
    }
    write_frame(&mut send, &[]).await?;
    send.finish()?;
    Ok(())
}

#[cfg(test)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn one_tombstone_out_of_512_paths_crosses_the_wire() -> Result<()> {
    use crate::{FolderReplica, Receiver};
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    let a = Receiver::open(&root.join("a"))?;
    let b = Receiver::open(&root.join("b"))?;
    let _node = a.start_peer("127.0.0.1:0".parse()?).await?;
    let src = root.join("src");
    let dst = root.join("dst");
    fs::create_dir(&src)?;
    fs::create_dir(&dst)?;
    let folder = FolderReplica::open(&a, &src)?;
    folder.create_repository().await?;
    let _served = folder.serve();
    let invite = folder.share_code(ShareCodeKind::Temporary).await?;
    FolderReplica::open(&b, &dst)?
        .join_repository(&invite)
        .await?;
    let mut catalog = Catalog::open(&a.in_folder(&src)?.state)?;
    let (peer, owner) = catalog.replica_owner()?.unwrap();
    let key = Catalog::open(&a.identity_state)?.identity()?;
    let mut view = View::default();
    let mut edits = Vec::new();
    for n in 0..512 {
        let path = format!("doc-{n}");
        let file = FileEntry {
            path: path.clone(),
            hash: blake3::hash(b"x").to_hex().to_string(),
            size: 1,
            preview_hash: None,
            times: None,
            mtime: None,
            created: None,
        };
        edits.push(view.sign(&key, &owner.ticket, 0, path, None, Some(file))?);
    }
    view.merge(&[], 0, edits.clone());
    let deletion = view.sign(&key, &owner.ticket, 0, "doc-17".into(), None, None)?;
    edits.push(deletion);
    catalog.save_index(peer, &[], None, Some(&owner), edits, false)?;
    let receiver = b.in_folder(&dst)?;
    let member = Catalog::open(&receiver.state)?.replica(peer)?.unwrap();
    let client = receiver.replica_client(peer, member)?;
    let ep = endpoint(client.identity.clone(), None).await?;
    let conn = client.connect(&ep, client.candidates()?[0], &[]).await?;
    let pending = client.read_changes(&conn, Some(&view)).await?;
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].path, "doc-17");
    assert!(pending[0].file.is_none());
    let all: Vec<_> = catalog.member_view()?.pending.into_values().collect();
    let compared = candidates(catalog.member_view()?, &summary(&view)).len();
    let diff = BUCKETS * 32 + compared * 33 + serde_json::to_vec(&pending)?.len();
    let full = serde_json::to_vec(&all)?.len();
    eprintln!("index payload excluding headers: {diff} vs {full} bytes");
    assert!(diff < full / 10);
    view.merge(&[], 0, pending);
    assert!(client.read_changes(&conn, Some(&view)).await?.is_empty());
    ep.close().await;
    Ok(())
}
