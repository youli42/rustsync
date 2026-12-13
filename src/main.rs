use std::{net::SocketAddr, path::PathBuf};

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use rustsync::{FolderReplica, Receiver, ShareCodeKind};

#[derive(Parser)]
#[command(
    version,
    about = "Browse and fetch files from a paired RustSync device"
)]
struct Cli {
    /// Local state directory for this device. Keep it outside shared folders.
    #[arg(long, global = true, default_value = ".rustsync")]
    state: PathBuf,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Print this device's public ID for pairing.
    Id,
    /// Create, reopen or join an equal-peer repository and sync until Ctrl+C.
    Repo {
        directory: PathBuf,
        /// Read a member's invitation from standard input to join.
        #[arg(long)]
        join: bool,
        /// Listen on this address. Use a LAN address to share across devices.
        #[arg(long, default_value = "0.0.0.0:48223")]
        bind: SocketAddr,
        /// Print a reusable invitation instead of a single-use code.
        #[arg(long)]
        permanent: bool,
    },
    /// Publish a snapshot of a local directory until Ctrl+C.
    Share {
        directory: PathBuf,
        /// Local socket address. Use this computer's LAN IP to share across devices.
        #[arg(long)]
        bind: Option<SocketAddr>,
        /// Manually authorize a receiver. Omit to generate a share code.
        #[arg(long, conflicts_with = "permanent")]
        allow: Vec<String>,
        /// Generate a reusable share code. By default the code is valid once for 15 minutes.
        #[arg(long)]
        permanent: bool,
        /// IP address or DNS name to include in the pairing details. Repeat for multiple hosts.
        #[arg(long = "host", conflicts_with = "clear_hosts")]
        hosts: Vec<String>,
        /// Remove saved predefined hosts for this folder.
        #[arg(long)]
        clear_hosts: bool,
    },
    /// Refresh the shared folder. Use --all to keep every file available offline.
    Sync {
        /// Share code or pairing address printed by the publisher.
        peer: String,
        /// IP address or DNS name to try on the publisher's port. Repeat to set multiple hosts.
        #[arg(long = "host", conflicts_with = "clear_hosts")]
        hosts: Vec<String>,
        /// Remove saved predefined hosts when this sync succeeds.
        #[arg(long)]
        clear_hosts: bool,
        /// Fetch all files, reusing unchanged content from previous downloads.
        #[arg(long)]
        all: bool,
    },
    /// Serve this member's cached files, optionally joining a share first.
    Serve {
        /// Share code or pairing address. Omit to serve the current share.
        peer: Option<String>,
        /// Local address on which other members can reach this node.
        #[arg(long, default_value = "0.0.0.0:48223")]
        bind: SocketAddr,
    },
    /// List the saved index and local cache status, including while offline.
    List,
    /// Fetch a file by its relative path in the saved index.
    Get { path: String },
    /// Print the local JPEG thumbnail path, including while offline.
    Preview { path: String },
    /// Release a local file body and keep its index entry and thumbnail.
    Release { path: String },
}

#[tokio::main]
async fn main() -> Result<()> {
    // Keep the command state machine off the small Windows main thread stack.
    tokio::spawn(run()).await?
}

async fn run() -> Result<()> {
    let Cli { state, command } = Cli::parse();
    let receiver = Receiver::open(&state)?;
    let _network = if matches!(command, Command::Sync { .. } | Command::Get { .. }) {
        receiver.join_saved_network().await.unwrap_or_else(|err| {
            eprintln!("Mesh unavailable: {err:#}");
            None
        })
    } else {
        None
    };
    match command {
        Command::Repo {
            directory,
            join,
            bind,
            permanent,
        } => {
            let folder = FolderReplica::open(&receiver, &directory)?;
            let node = receiver.start_peer(bind).await?;
            let pairing = if join {
                eprintln!("Enter a repository invitation:");
                let mut invitation = String::new();
                std::io::stdin().read_line(&mut invitation)?;
                folder.join_repository(&invitation).await?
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
            let stopped = tokio::signal::ctrl_c();
            tokio::pin!(stopped);
            loop {
                tokio::select! {
                    result = &mut stopped => { result?; break; }
                    _ = interval.tick() => {
                        let sync = folder.sync(&pairing, folder.backup_deleted()?, false);
                        if let Err(error) = Box::pin(sync).await {
                            eprintln!("Sync will retry: {error:#}");
                        }
                    }
                }
            }
            drop(registration);
            node.stop().await?;
        }
        Command::Share {
            directory,
            bind,
            allow,
            permanent,
            hosts,
            clear_hosts,
        } => {
            let uses_code = allow.is_empty();
            let bind = bind.unwrap_or_else(|| {
                if uses_code {
                    "0.0.0.0:48222"
                } else {
                    "127.0.0.1:0"
                }
                .parse()
                .expect("default bind is valid")
            });
            let mut active = if uses_code {
                receiver.create_share(&directory, bind).await?
            } else {
                receiver.start_share(&directory, bind, &allow).await?
            };
            if (clear_hosts || !hosts.is_empty())
                && let Err(error) = active.set_predefined_hosts(&hosts)
            {
                let _ = active.stop().await;
                return Err(error);
            }
            if uses_code {
                let kind = if permanent {
                    ShareCodeKind::Permanent
                } else {
                    ShareCodeKind::Temporary
                };
                println!("{}", active.share_code(kind).await?);
            } else {
                println!("{}", active.info().pairing);
                for host in &active.info().predefined_hosts {
                    println!("{host}");
                }
            }
            eprintln!(
                "Sharing {} indexed file(s). Press Ctrl+C to stop.",
                active.info().files
            );
            let signal = tokio::signal::ctrl_c().await;
            active.stop().await?;
            signal?;
        }
        Command::Id => println!("{}", receiver.device_id()?),
        Command::Serve { peer, bind } => {
            let node = receiver.start_peer(bind).await?;
            if let Some(peer) = peer {
                receiver.sync(&peer).await?;
            }
            println!("{}", node.pairing());
            let signal = tokio::signal::ctrl_c().await;
            node.stop().await?;
            signal?;
        }
        Command::Sync {
            peer,
            hosts,
            clear_hosts,
            all,
        } => {
            let override_hosts = clear_hosts || !hosts.is_empty();
            if all {
                let report = receiver
                    .sync_all(&peer, override_hosts.then_some(&hosts))
                    .await?;
                println!(
                    "Synced {} file(s), downloaded {} file bytes",
                    report.files, report.downloaded_bytes
                );
            } else {
                let count = if override_hosts {
                    receiver.sync_with_hosts(&peer, &hosts).await?
                } else {
                    receiver.sync(&peer).await?
                };
                println!("Indexed {count} file(s)");
            }
        }
        Command::List => {
            let index = receiver
                .index()?
                .context("no local index yet; run sync first")?;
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
        Command::Get { path } => println!("{}", receiver.get(&path).await?.display()),
        Command::Preview { path } => println!("{}", receiver.preview(&path)?.path.display()),
        Command::Release { path } => {
            let freed = receiver.release(&path)?;
            println!("Released {path:?} ({freed} bytes freed)");
        }
    }
    Ok(())
}
