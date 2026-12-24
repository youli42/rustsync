use super::*;
use crate::network::{
    Peer,
    parts::batch::{BATCH_LIMIT, COUNT, FILE_LIMIT, Session},
};

type BatchResult<'a> =
    std::pin::Pin<Box<dyn Future<Output = Result<(BTreeSet<String>, u64)>> + Send + 'a>>;
pub(super) enum Body {
    Cache(PathBuf),
    Manifest(
        crate::network::parts::Plan,
        Option<crate::transfer::Transfer>,
    ),
}
impl FolderReplica {
    pub(super) async fn fetch_one(
        &self,
        catalog: &mut Catalog,
        peer: Peer,
        entry: &FileEntry,
        direct: bool,
    ) -> Result<(Body, u64)> {
        if direct
            && peer.share.is_some()
            && crate::network::parts::supported(entry)
            && let Some(replica) = catalog.download_sources(peer, entry)?.0
        {
            let _file = crate::measure::start("file").bytes(entry.size);
            let hosts = self.receiver.received_hosts(catalog, peer)?;
            let client = self.receiver.replica_client(peer, replica)?;
            match client.download_manifest(entry, &hosts).await {
                Ok((plan, bytes, transfer)) => return Ok((Body::Manifest(plan, transfer), bytes)),
                Err(error) => eprintln!("块清单不可用，回退到普通下载：{error:#}"),
            }
        }
        let (path, bytes) = self
            .receiver
            .get_with_mode(catalog, peer, entry, !direct)
            .await?;
        Ok((Body::Cache(path), bytes))
    }

    /// 仅处理无工作副本、无旧版本的分块下载。其他路径沿用冲突、保留和多源恢复流程。
    pub(super) fn fetch_new_blocks<'a>(
        &'a self,
        catalog: &'a mut Catalog,
        peer: Peer,
        session: &'a mut Session,
        mut candidates: Vec<FileEntry>,
    ) -> BatchResult<'a> {
        Box::pin(async move {
            let mut handled = BTreeSet::new();
            let mut received = 0;
            candidates.retain(|f| (1..=FILE_LIMIT).contains(&f.size));
            let mut files = candidates.iter().peekable();
            if session.disabled || peer.share.is_none() || files.peek().is_none() {
                return Ok((handled, received));
            }
            let Some(replica) = catalog.replica(peer)? else {
                return Ok((handled, received));
            };
            let client = self.receiver.replica_client(peer, replica)?;
            let hosts = self.receiver.received_hosts(catalog, peer)?;
            let mut db = crate::blocks::open(&self.receiver.state)?;
            while files.peek().is_some() {
                let mut bytes = 0;
                let mut jobs = Vec::new();
                let mut entries = Vec::new();
                while entries.len() < COUNT
                    && let Some(&entry) = files.peek()
                    && bytes + entry.size <= BATCH_LIMIT
                {
                    files.next();
                    if let Some(job) = self.downloads.begin(&entry.path, false) {
                        jobs.push((job, crate::measure::start("file").bytes(entry.size)));
                        entries.push(entry);
                        bytes += entry.size;
                    }
                }
                if entries.is_empty() {
                    continue;
                }
                let (plans, count) = match session.fetch(&client, &hosts, &entries).await {
                    Ok(data) => data,
                    Err(error) => {
                        eprintln!("批量下载不可用，回退到单文件传输：{error:#}");
                        session.disabled = true;
                        break;
                    }
                };
                received += count;
                let _guard = self.lock().await?;
                let mut completed = Vec::new();
                for ((entry, (job, _file)), plan) in entries.into_iter().zip(jobs).zip(plans) {
                    handled.insert(entry.path.clone());
                    if !job.finish_if_current() {
                        handled.remove(entry.path.as_str());
                        continue;
                    };
                    let settings = catalog.storage_config()?;
                    ensure!(
                        settings.kind == Some(StorageKind::Blocks) && settings.rebuilding.is_none(),
                        "存储布局已变化"
                    );
                    if catalog.is_released(entry)?
                        || catalog.current_policy(&entry.path)? == Some(Availability::Online)
                    {
                        continue;
                    }
                    catalog.download_sources(peer, entry)?;
                    if let Err(err) = crate::blocks::record_manifest(
                        &mut db,
                        entry,
                        &plan,
                        settings.options.history_limit,
                    ) {
                        // 已有块可能被独立清理。版本事务已回滚，仍可尝试原下载路径。
                        eprintln!("分块清单无法提交，重新核对单个文件：{err:#}");
                        handled.remove(entry.path.as_str());
                        continue;
                    }
                    completed.push((entry, true));
                }
                catalog.complete_batch(&completed)?;
            }
            Ok((handled, received))
        })
    }
}
