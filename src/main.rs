mod catalog;
mod network;

use std::{fs, net::SocketAddr, path::PathBuf};

use anyhow::{Context, Result, ensure};
use catalog::{Catalog, Share};
use clap::{Parser, Subcommand};
use iroh::EndpointId;
use network::Peer;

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
        allow: Vec<EndpointId>,
    },
    /// Fetch a paired device's directory index without downloading its files.
    Sync {
        /// Pairing address printed by the publisher (device-id@ip:port).
        peer: Peer,
    },
    /// List the saved index and local cache status, including while offline.
    List,
    /// Fetch a file by its relative path in the saved index.
    Get { path: String },
}

#[tokio::main]
async fn main() -> Result<()> {
    let Cli { state, command } = Cli::parse();
    fs::create_dir_all(&state).with_context(|| format!("create state at {}", state.display()))?;
    let state = state.canonicalize().context("resolve state directory")?;

    if let Command::Share {
        directory,
        bind,
        allow,
    } = command
    {
        let root = directory
            .canonicalize()
            .context("resolve shared directory")?;
        ensure!(
            !state.starts_with(&root),
            "state must be outside the shared directory"
        );
        let share = Share::scan(&root)?;
        let identity = Catalog::open(&state)?.identity()?;
        return network::serve(identity, bind, allow, share).await;
    }

    let mut catalog = Catalog::open(&state)?;
    match command {
        Command::Id => println!("{}", catalog.identity()?.public()),
        Command::Sync { peer } => {
            let entries = network::fetch_index(catalog.identity()?, peer).await?;
            catalog.save_index(peer, &entries)?;
            println!("Indexed {} file(s) from {}", entries.len(), peer.id);
        }
        Command::List => {
            let entries = catalog.entries()?;
            println!("STATUS\tBYTES\tPATH");
            for entry in entries {
                let cache = state.join("cache").join(&entry.hash);
                let present = fs::metadata(cache)
                    .is_ok_and(|meta| meta.is_file() && meta.len() == entry.size);
                let status = if present { "local" } else { "not-downloaded" };
                println!("{status}\t{}\t{}", entry.size, entry.path);
            }
        }
        Command::Get { path } => {
            let (peer, entry) = catalog.lookup(&path)?;
            let destination =
                network::fetch_file(catalog.identity()?, peer, &entry, &state).await?;
            println!("{}", destination.display());
        }
        Command::Share { .. } => unreachable!("publisher handled before opening the catalog"),
    }
    Ok(())
}
