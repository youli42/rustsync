use std::{net::SocketAddr, path::PathBuf};

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use rustsync::Receiver;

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
    /// Publish a snapshot of a local directory until Ctrl+C.
    Share {
        directory: PathBuf,
        /// Local socket address. Use this computer's LAN IP to share across devices.
        #[arg(long, default_value = "127.0.0.1:0")]
        bind: SocketAddr,
        /// Public ID of an authorized receiver. Repeat to allow multiple receivers.
        #[arg(long, required = true)]
        allow: Vec<String>,
    },
    /// Fetch a paired device's index and thumbnails without downloading the original files.
    Sync {
        /// Pairing address printed by the publisher (device-id@ip:port).
        peer: String,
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
    let Cli { state, command } = Cli::parse();
    let receiver = Receiver::open(&state)?;
    match command {
        Command::Share {
            directory,
            bind,
            allow,
        } => {
            let active = receiver.start_share(&directory, bind, &allow).await?;
            println!("{}", active.info().pairing);
            eprintln!(
                "Sharing {} indexed file(s). Press Ctrl+C to stop.",
                active.info().files
            );
            let signal = tokio::signal::ctrl_c().await;
            active.stop().await?;
            signal?;
        }
        Command::Id => println!("{}", receiver.device_id()?),
        Command::Sync { peer } => {
            let count = receiver.sync(&peer).await?;
            let (id, _) = peer
                .trim()
                .split_once('@')
                .context("missing peer address")?;
            println!("Indexed {count} file(s) from {id}");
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
