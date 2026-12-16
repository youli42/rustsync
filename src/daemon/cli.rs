use super::*;
use clap::{Args, Subcommand};
use serde_json::{Value, json};
use std::io::{self, Write};

const SOCKET: &str = "/run/rustsync/control.sock";

#[derive(Args)]
pub(crate) struct Options {
    #[arg(long, default_value = "/srv/rustsync")]
    pub root: PathBuf,
    #[arg(long, default_value = "/var/lib/rustsync")]
    pub data: PathBuf,
    #[arg(long, default_value = "/etc/rustsync")]
    pub config: PathBuf,
    #[arg(long, default_value = SOCKET)]
    pub socket: PathBuf,
    #[arg(long, default_value = "127.0.0.1:8484")]
    pub web: SocketAddr,
    #[arg(long, default_value = "127.0.0.1:48223")]
    pub bind: SocketAddr,
}

#[derive(Subcommand)]
pub(crate) enum Service {
    /// Run the shared HTTPS and local control service.
    Daemon(Options),
    /// Run portable HTTPS management beside the executable.
    Web {
        /// Listen on all IPv4 interfaces. Set a password at the first launch.
        #[arg(long)]
        lan: bool,
        #[arg(long, default_value_t = 8484, value_parser = clap::value_parser!(u16).range(1..))]
        port: u16,
        /// Override the portable directory (config, data and files).
        #[arg(long)]
        data: Option<PathBuf>,
    },
    /// Inspect the running daemon.
    Status,
    /// Show live transfers.
    Transfers,
    /// List connected devices and routes.
    Devices,
    /// Read the last 100 systemd log entries.
    Logs,
    /// Manage repositories on the running daemon (name or repository ID).
    Ctl {
        #[arg(long, default_value = SOCKET)]
        socket: PathBuf,
        #[command(subcommand)]
        command: Operation,
    },
}
#[derive(Subcommand)]
pub(crate) enum Operation {
    List,
    Create {
        directory: String,
        #[arg(long)]
        selective: bool,
    },
    /// Read the RS3 invitation from stdin.
    Join {
        directory: String,
        #[arg(long)]
        selective: bool,
    },
    Pause {
        id: String,
    },
    Resume {
        id: String,
    },
    Sync {
        id: String,
    },
    Mode {
        id: String,
        #[arg(value_parser=["full","selective"])]
        mode: String,
    },
    Invite {
        id: String,
        #[arg(long)]
        permanent: bool,
    },
    /// Unregister the repository without removing local files.
    Stop {
        id: String,
    },
    /// Run a management operation with a JSON object on stdin.
    Call {
        command: String,
    },
}

pub(crate) async fn run(action: Service) -> anyhow::Result<()> {
    // Use the same TLS provider as the RS3 peer.
    #[allow(deprecated)]
    let _ = rustls::crypto::ring::default_provider().install_default();
    let (socket, op) = match action {
        Service::Daemon(args) => return serve(args, None).await,
        Service::Web { lan, port, data } => return portable::run(lan, port, data).await,
        Service::Logs => {
            let status = std::process::Command::new("journalctl")
                .args(["-u", "rustsync.service", "-n", "100", "--no-pager"])
                .status()?;
            ensure!(status.success(), "journalctl failed");
            return Ok(());
        }
        Service::Ctl { socket, command } => (socket, command),
        Service::Status => (SOCKET.into(), Operation::List),
        Service::Transfers => return print(Path::new(SOCKET), "transfer_status", json!({})).await,
        Service::Devices => return print(Path::new(SOCKET), "devices", json!({})).await,
    };
    let mode = |selective: bool| if selective { "selective" } else { "full" };
    let (key, args) = match op {
        Operation::List => ("status", json!({})),
        Operation::Create {
            directory,
            selective,
        } => (
            "start_share",
            json!({"directory":directory,"mode":mode(selective)}),
        ),
        Operation::Join {
            directory,
            selective,
        } => {
            let mut code = String::new();
            std::io::stdin().read_line(&mut code)?;
            (
                "join_share",
                json!({"directory":directory,"mode":mode(selective),"pairing":code.trim()}),
            )
        }
        Operation::Pause { id } => ("set_sync_paused", json!({"id":id,"paused":true})),
        Operation::Resume { id } => ("set_sync_paused", json!({"id":id,"paused":false})),
        Operation::Sync { id } => ("sync_folder", json!({"id":id})),
        Operation::Mode { id, mode } => ("set_sync_mode", json!({"id":id,"mode":mode})),
        Operation::Invite { id, permanent } => (
            "get_share_code",
            json!({"id":id,"kind":if permanent{"permanent"}else{"temporary"}}),
        ),
        Operation::Stop { id } => ("stop_share", json!({"id":id})),
        Operation::Call { command } => {
            return print(
                &socket,
                &command,
                serde_json::from_reader(std::io::stdin())?,
            )
            .await;
        }
    };
    print(&socket, key, args).await
}

async fn print(socket: &Path, key: &str, args: Value) -> anyhow::Result<()> {
    let result = reqwest::Client::builder()
        .no_proxy()
        .unix_socket(socket.to_owned())
        .build()?
        .post(format!("http://localhost/api/{key}"))
        .json(&args)
        .send()
        .await
        .context("cannot reach daemon control socket")?;
    ensure!(result.status().is_success(), "{}", result.text().await?);
    let value: Value = result.json().await?;
    let output = match value {
        Value::String(s) => s,
        Value::Null => "OK".to_owned(),
        _ => serde_json::to_string_pretty(&value)?,
    };
    // Consumers such as grep -q may exit after the first matching line.
    if let Err(error) = writeln!(io::stdout().lock(), "{output}")
        && error.kind() != io::ErrorKind::BrokenPipe
    {
        return Err(error.into());
    }
    Ok(())
}
