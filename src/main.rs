#[cfg(target_os = "linux")]
mod daemon;
use std::{net::SocketAddr, path::PathBuf};

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use rustsync::{FolderReplica, Receiver, ShareCodeKind};

#[derive(Parser)]
#[command(version, about = "Synchronize equal-peer RustSync repositories")]
struct Cli {
    /// Local state directory for this device. Keep it outside shared folders.
    #[arg(long, global = true, default_value = ".rustsync")]
    state: PathBuf,
    /// Additional direct IP:port candidates for known members.
    #[arg(long = "host", global = true)]
    hosts: Vec<SocketAddr>,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    #[cfg(target_os = "linux")]
    #[command(flatten)]
    Service(daemon::Service),
    /// Print this device's public ID for pairing.
    Id,
    /// Create, reopen or join an equal-peer repository and sync until Ctrl+C.
    #[command(visible_alias = "share")]
    Repo {
        directory: PathBuf,
        /// Read a member's invitation from standard input to join.
        #[arg(long)]
        join: bool,
        /// Listen on this address. Use a LAN address to share across devices.
        #[arg(long, default_value = "0.0.0.0:48223")]
        bind: SocketAddr,
        /// Print a permanent invitation instead of a reusable 15-minute code.
        #[arg(long)]
        permanent: bool,
    },
    /// Synchronize once, optionally joining with an RS4 invitation on stdin.
    Sync {
        directory: PathBuf,
        #[arg(long)]
        join: bool,
        /// Refresh metadata only, without publishing local edits or downloading files.
        #[arg(long)]
        index_only: bool,
        /// Persist on-demand sync for this repository, allowing local release.
        #[arg(long)]
        selective: bool,
    },
    /// 只读巡检分块与所有版本，修复需要显式指定一个来源。
    Audit {
        directory: PathBuf,
        /// 从指定的可信仓库副本读取匹配的块。
        #[arg(long, conflicts_with = "repair_peers")]
        repair_from: Option<PathBuf>,
        /// 只通过现有成员身份请求当前共享文件。
        #[arg(long)]
        repair_peers: bool,
    },
    /// List this repository's saved index, even while offline.
    List { directory: PathBuf },
    /// Download one file into its repository directory.
    Get { directory: PathBuf, path: String },
    /// Print the cached thumbnail path.
    Preview { directory: PathBuf, path: String },
    /// Release a local file only after verifying another member's copy.
    Release { directory: PathBuf, path: String },
}

#[tokio::main]
async fn main() -> Result<()> {
    // Keep the command state machine off the small Windows main thread stack.
    tokio::spawn(run()).await?
}

async fn existing(
    device: &Receiver,
    directory: &std::path::Path,
) -> Result<(FolderReplica, String)> {
    let folder = FolderReplica::restore_async(device, &directory.canonicalize()?, None).await?;
    let pairing = folder
        .repository_pairing()?
        .context("请先使用 repo 创建仓库，或使用 --join 加入")?;
    Ok((folder, pairing))
}

async fn join(folder: &FolderReplica) -> Result<String> {
    eprintln!("Enter an RS4 repository invitation:");
    let mut invitation = String::new();
    std::io::stdin().read_line(&mut invitation)?;
    folder.join_repository(&invitation).await
}

async fn run() -> Result<()> {
    let Cli {
        state,
        command,
        hosts,
    } = Cli::parse();
    #[cfg(target_os = "linux")]
    if let Command::Service(service) = command {
        return daemon::run(service).await;
    }
    if let Command::Audit {
        directory,
        repair_from,
        repair_peers,
    } = command
    {
        let repair = if let Some(trusted) = repair_from {
            Some(rustsync::blocks::repair_from(&directory, &trusted)?)
        } else if repair_peers {
            anyhow::ensure!(
                state.is_dir() && directory.join(".RustSync/index.sqlite3").is_file(),
                "需要已有的设备身份与仓库索引"
            );
            let receiver = Receiver::open_device(&state)?;
            receiver.set_direct_hosts(&hosts)?;
            let folder =
                FolderReplica::restore_async(&receiver, &directory.canonicalize()?, None).await?;
            Some(folder.repair_blocks().await?)
        } else {
            None
        };
        let bad = rustsync::blocks::audit(&directory)?;
        let report = rustsync::blocks::verify(&directory)?;
        println!(
            "{}",
            serde_json::to_string_pretty(
                &serde_json::json!({"blocks":bad,"integrity":report,"repair":repair})
            )?
        );
        anyhow::ensure!(
            bad.is_empty() && report.damaged == 0,
            "仍有损坏记录，请保留原始数据并检查来源"
        );
        return Ok(());
    }
    let receiver = Receiver::open_device(&state)?;
    receiver.set_direct_hosts(&hosts)?;
    match command {
        #[cfg(target_os = "linux")]
        Command::Service(_) => unreachable!(),
        Command::Audit { .. } => unreachable!(),
        Command::Repo {
            directory,
            join: joining,
            bind,
            permanent,
        } => {
            let folder = FolderReplica::open_async(&receiver, &directory).await?;
            folder.enable_file_history()?;
            let node = receiver.start_peer(bind).await?;
            let pairing = if joining {
                join(&folder).await?
            } else {
                Box::pin(folder.create_repository()).await?
            };
            let registration = folder.serve();
            let kind = if permanent {
                ShareCodeKind::Permanent
            } else {
                ShareCodeKind::Temporary
            };
            println!("{}", folder.share_code(kind).await?);
            eprintln!("Syncing {pairing}. Press Ctrl+C to stop.");
            let mut interval = tokio::time::interval(std::time::Duration::from_secs(3));
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            let mut backoff = rustsync::SyncBackoff::default();
            let stopped = tokio::signal::ctrl_c();
            tokio::pin!(stopped);
            loop {
                tokio::select! {
                    result = &mut stopped => { result?; break; }
                    _ = interval.tick() => {
                        if !backoff.due() { continue; }
                        let sync = folder.sync(&pairing, folder.backup_deleted()?, false);
                        let result = Box::pin(sync).await;
                        backoff.record(result.as_ref().ok());
                        if let Err(error) = result {
                            eprintln!("Sync will retry: {error:#}");
                        }
                    }
                }
            }
            drop(registration);
            node.stop().await?;
        }
        Command::Id => println!("{}", receiver.device_id()?),
        Command::Sync {
            directory,
            join: joining,
            index_only,
            selective,
        } => {
            let (folder, pairing) = if joining {
                let folder = FolderReplica::open_async(&receiver, &directory).await?;
                folder.enable_file_history()?;
                let pairing = join(&folder).await?;
                (folder, pairing)
            } else {
                existing(&receiver, &directory).await?
            };
            if selective {
                folder.set_sync_mode(rustsync::SyncMode::Selective)?;
            }
            if index_only {
                folder.sync_index_only(&pairing).await?;
                let index = folder.index()?.context("缺少本机索引")?;
                println!("Indexed {} file(s)", index.files.len());
            } else {
                let report =
                    Box::pin(folder.sync(&pairing, folder.backup_deleted()?, false)).await?;
                if let Some(warning) = report.peers.warning() {
                    eprintln!(
                        "{warning} ({}/{})",
                        report.peers.succeeded, report.peers.attempted
                    );
                }
                println!(
                    "Indexed {} file(s), downloaded {} file bytes",
                    report.files, report.downloaded_bytes
                );
            }
        }
        Command::List { directory } => {
            let (folder, _) = existing(&receiver, &directory).await?;
            let index = folder.index()?.context("缺少本机索引")?;
            println!("STATUS\tBYTES\tPATH");
            for file in index.files {
                let status = if file.local {
                    "local"
                } else {
                    "not-downloaded"
                };
                println!("{status}\t{}\t{}", file.size, file.path);
            }
        }
        Command::Get { directory, path } => {
            let (folder, _) = existing(&receiver, &directory).await?;
            folder.download(&path).await?;
            println!("{}", folder.local_path(&path)?.display());
        }
        Command::Preview { directory, path } => {
            let (folder, _) = existing(&receiver, &directory).await?;
            println!("{}", folder.preview(&path)?.path.display());
        }
        Command::Release { directory, path } => {
            let (folder, _) = existing(&receiver, &directory).await?;
            let freed = folder.release(&path).await?;
            println!("Released {path:?} ({freed} bytes freed)");
        }
    }
    Ok(())
}
