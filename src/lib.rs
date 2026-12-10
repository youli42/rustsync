mod catalog;
mod network;
mod thumbnail;

use std::{
    collections::BTreeMap,
    fs,
    net::SocketAddr,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, ensure};
use catalog::{Catalog, Share};
use iroh::EndpointId;
use serde::Serialize;

/// Local device state shared by the CLI and desktop receiver.
#[derive(Clone)]
pub struct Receiver {
    state: PathBuf,
    direct_peers: network::DirectPeers,
}

#[derive(Serialize)]
pub struct IndexSnapshot {
    pub peer: String,
    pub files: Vec<FileStatus>,
}

#[derive(Clone, Serialize)]
pub struct FileStatus {
    pub path: String,
    pub size: u64,
    pub local: bool,
    pub has_preview: bool,
}

pub struct Preview {
    pub path: PathBuf,
    pub jpeg: Vec<u8>,
}

#[derive(Clone, Serialize)]
pub struct ShareInfo {
    pub directory: PathBuf,
    pub pairing: String,
    pub files: usize,
    pub entries: Vec<FileStatus>,
    pub allowed: Vec<String>,
}

pub struct PublishedShare {
    info: ShareInfo,
    running: network::RunningShare,
}

impl PublishedShare {
    pub fn info(&self) -> &ShareInfo {
        &self.info
    }

    pub async fn stop(self) -> Result<()> {
        self.running.stop().await
    }
}

impl Receiver {
    pub fn open(state: &Path) -> Result<Self> {
        fs::create_dir_all(state)
            .with_context(|| format!("create state at {}", state.display()))?;
        let state = state.canonicalize().context("resolve state directory")?;
        Ok(Self {
            state,
            direct_peers: network::DirectPeers::default(),
        })
    }

    pub fn device_id(&self) -> Result<String> {
        Ok(Catalog::open(&self.state)?.identity()?.public().to_string())
    }

    pub fn index(&self) -> Result<Option<IndexSnapshot>> {
        Catalog::open(&self.state)?.index(&self.state)
    }

    /// Observe device IDs with active direct sessions on this instance.
    pub fn direct_peers(&self) -> tokio::sync::watch::Receiver<BTreeMap<String, usize>> {
        self.direct_peers.watch()
    }

    pub async fn sync(&self, pairing: &str) -> Result<usize> {
        let peer = pairing.trim().parse()?;
        self.refresh_index(peer, false).await
    }

    /// 重新拉取发布端索引并落库；文件改动后不需要重启发布端。
    async fn refresh_index(&self, peer: network::Peer, only_current: bool) -> Result<usize> {
        // 串行化同一状态目录的索引同步，包括其他进程。缩略图从检查缓存到
        // 提交索引之间，不能被另一轮同步的垃圾回收删除。
        let state = self.state.clone();
        let _sync_lock = tokio::task::spawn_blocking(move || Catalog::lock_sync(&state)).await??;
        let mut catalog = Catalog::open(&self.state)?;
        if only_current {
            ensure!(
                catalog.source()? == Some(peer),
                "the selected publisher changed during download"
            );
        }
        let entries =
            network::fetch_index(catalog.identity()?, peer, &self.state, &self.direct_peers)
                .await?;
        catalog.save_index(peer, &entries)?;
        if let Err(error) = catalog.collect_garbage(&self.state) {
            eprintln!("Cache cleanup skipped: {error:#}");
        }
        Ok(entries.len())
    }

    /// 下载时发现发布端内容和索引不一致，就刷新索引再试一次。
    pub async fn get(&self, path: &str) -> Result<PathBuf> {
        let mut catalog = Catalog::open(&self.state)?;
        let (peer, entry) = catalog.lookup(path)?;
        match self.get_once(&mut catalog, peer, &entry).await {
            Ok(path) => Ok(path),
            Err(error) if error.downcast_ref::<network::StaleFile>().is_some() => {
                self.refresh_index(peer, true).await?;
                let (current, entry) = catalog.lookup(path)?;
                ensure!(
                    current == peer,
                    "the selected publisher changed during download"
                );
                self.get_once(&mut catalog, peer, &entry).await
            }
            Err(error) => Err(error),
        }
    }

    async fn get_once(
        &self,
        catalog: &mut Catalog,
        peer: network::Peer,
        entry: &catalog::FileEntry,
    ) -> Result<PathBuf> {
        if let Some(path) = catalog.materialize(peer, entry, &self.state, None)? {
            return Ok(path);
        }

        let body = network::fetch_file(
            catalog.identity()?,
            peer,
            entry,
            &self.state,
            &self.direct_peers,
        )
        .await?;
        catalog
            .materialize(peer, entry, &self.state, Some(body))?
            .context("downloaded file was not saved to the cache")
    }

    pub fn preview(&self, path: &str) -> Result<Preview> {
        let (_, entry) = Catalog::open(&self.state)?.lookup(path)?;
        let hash = entry
            .preview_hash
            .context("the index has no thumbnail for this file")?;
        let jpeg = thumbnail::read(&self.state, &hash)
            .context("local thumbnail is missing or damaged; sync again")?;
        Ok(Preview {
            path: thumbnail::path(&self.state, &hash)?,
            jpeg,
        })
    }

    pub fn release(&self, path: &str) -> Result<u64> {
        Catalog::open(&self.state)?.release(path, &self.state)
    }

    pub fn index_sizes(&self) -> Result<[u64; 2]> {
        let catalog =
            fs::metadata(self.state.join("index.sqlite3")).map_or(0, |metadata| metadata.len());
        let mut previews = 0;
        match fs::read_dir(self.state.join("previews")) {
            Ok(files) => {
                for file in files {
                    let metadata = file?.metadata()?;
                    if metadata.is_file() {
                        previews += metadata.len();
                    }
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error).context("read thumbnail cache sizes"),
        }
        Ok([catalog, previews])
    }

    pub async fn start_share(
        &self,
        directory: &Path,
        bind: SocketAddr,
        allowed: &[String],
    ) -> Result<PublishedShare> {
        ensure!(
            !allowed.is_empty(),
            "authorize at least one receiver device ID"
        );
        ensure!(
            !bind.ip().is_unspecified(),
            "use a specific IP address for publishing"
        );
        let allowed = allowed
            .iter()
            .map(|id| id.trim().parse::<EndpointId>())
            .collect::<Result<Vec<_>, _>>()
            .context("invalid authorized receiver device ID")?;

        let state = self.state.clone();
        let directory = directory.to_owned();
        let (directory, share, identity, allowed) = tokio::task::spawn_blocking(move || {
            let root = directory
                .canonicalize()
                .context("resolve shared directory")?;
            ensure!(
                !state.starts_with(&root),
                "state must be outside the shared directory"
            );
            let identity = Catalog::open(&state)?.identity()?;
            ensure!(
                !allowed.contains(&identity.public()),
                "authorize a different device ID"
            );
            let share = Share::scan(&root, &state)?;
            Ok::<_, anyhow::Error>((directory, share, identity, allowed))
        })
        .await
        .context("scan the shared folder")??;
        let index = share.snapshot();
        let files = index.len();
        let entries = index
            .into_iter()
            .map(|entry| FileStatus {
                path: entry.path.clone(),
                size: entry.size,
                local: true,
                has_preview: false,
            })
            .collect();
        let allowed_ids = allowed.iter().map(ToString::to_string).collect();
        let running =
            network::start_share(identity, bind, allowed, share, self.direct_peers.clone()).await?;
        let info = ShareInfo {
            directory,
            pairing: running.peer.to_string(),
            files,
            entries,
            allowed: allowed_ids,
        };
        Ok(PublishedShare { info, running })
    }
}
