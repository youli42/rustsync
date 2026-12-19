//! One HTTPS endpoint per local repository, separate from management and RS3.
mod filesystem;
mod http;
use crate::{catalog, services};
use anyhow::{Result, ensure};
use base64::{
    Engine,
    engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD},
};
use ring::rand::{SecureRandom, SystemRandom};
use serde::{Deserialize, Serialize};
pub use services::Host;
use std::{
    collections::BTreeMap,
    net::SocketAddr,
    sync::{Arc, RwLock, Weak},
};
use tokio::sync::Semaphore;

pub const ID: &str = "org.rustsync.webdav";

#[derive(Default)]
pub(crate) struct Plugin(Option<Server>);

impl<H: Host> services::Service<H> for Plugin {
    fn stop(&mut self) {
        self.0.take();
    }
    fn running(&self) -> bool {
        self.0.as_ref().is_some_and(|s| !s.task.is_finished())
    }
    fn configured(&self, config: &serde_json::Value) -> bool {
        config["enabled"] == true
    }
    fn descriptor(&self) -> services::Descriptor {
        services::Descriptor {
            id: ID,
            name: "WebDAV",
            api_version: 1,
        }
    }

    fn restore(&mut self, host: &Arc<H>, config: &serde_json::Value) -> Result<()> {
        self.0 = serde_json::from_value::<Config>(config.clone())?.restore(host)?;
        Ok(())
    }

    fn command(
        &mut self,
        host: &Arc<H>,
        config: Option<&serde_json::Value>,
        change: serde_json::Value,
        save: services::Save<'_>,
    ) -> Result<serde_json::Value> {
        let config = config
            .cloned()
            .map(serde_json::from_value::<Config>)
            .transpose()?
            .unwrap_or_default();
        let status =
            config.configure(host, &mut self.0, serde_json::from_value(change)?, |next| {
                save(serde_json::to_value(next).map_err(|e| e.to_string())?)
            })?;
        Ok(serde_json::to_value(status)?)
    }
}

#[derive(Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    Read,
    Write,
    Manage,
}

#[derive(Clone, Deserialize, Serialize, PartialEq, Eq)]
struct Grant {
    role: Role,
    root: String,
    digest: String,
}

#[derive(Clone, Deserialize, Serialize, Default)]
pub struct Config {
    pub enabled: bool,
    bind: Option<SocketAddr>,
    cert: String,
    key: String,
    grants: BTreeMap<String, Grant>,
}

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "lowercase", deny_unknown_fields)]
pub enum Change {
    Status,
    Enable {
        bind: SocketAddr,
    },
    Disable,
    Grant {
        name: String,
        role: Role,
        root: String,
    },
    Revoke {
        name: String,
    },
}

#[derive(Serialize)]
pub struct Status {
    enabled: bool,
    running: bool,
    bind: SocketAddr,
    fingerprint: String,
    certificate: String,
    users: Vec<User>,
    password: Option<String>,
}

#[derive(Serialize)]
struct User {
    name: String,
    role: Role,
    root: String,
}

type Grants = Arc<RwLock<BTreeMap<String, Grant>>>;

pub struct Server {
    handle: axum_server::Handle<SocketAddr>,
    grants: Grants,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Server {
    fn drop(&mut self) {
        self.grants.write().unwrap().clear();
        self.handle.shutdown();
    }
}

struct Endpoint<H> {
    host: Weak<H>,
    grants: Grants,
    bind: SocketAddr,
    slots: Arc<Semaphore>,
}

#[derive(Clone)]
struct Login {
    grants: Grants,
    name: String,
    grant: Grant,
}
impl Login {
    fn valid(&self) -> bool {
        self.grants.read().unwrap().get(&self.name) == Some(&self.grant)
    }
    fn full_path(&self, relative: &str) -> String {
        let root = &self.grant.root;
        if root.is_empty() {
            relative.to_owned()
        } else if relative.is_empty() {
            root.clone()
        } else {
            format!("{root}/{relative}")
        }
    }
}

fn validate(path: &str) -> Result<()> {
    catalog::validate_path(path)?;
    for part in path.split('/') {
        let base = part
            .split('.')
            .next()
            .unwrap()
            .trim_end()
            .to_ascii_uppercase();
        ensure!(
            !part.contains(['<', '>', '"', '|', '?', '*'])
                && !matches!(
                    base.as_str(),
                    "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
                )
                && !["COM", "LPT"]
                    .iter()
                    .any(|p| base.strip_prefix(p).is_some_and(|s| matches!(
                        s,
                        "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
                    ))),
            "路径包含保留名称"
        );
    }
    Ok(())
}

impl Config {
    fn status(&self, running: bool, password: Option<String>) -> Result<Status> {
        use rustls::pki_types::{CertificateDer, pem::PemObject};
        let fingerprint = if self.cert.is_empty() {
            String::new()
        } else {
            let der = CertificateDer::from_pem_slice(self.cert.as_bytes())?;
            ring::digest::digest(&ring::digest::SHA256, der.as_ref())
                .as_ref()
                .iter()
                .map(|b| format!("{b:02X}"))
                .collect::<Vec<_>>()
                .join(":")
        };
        Ok(Status {
            enabled: self.enabled,
            running,
            bind: self
                .bind
                .unwrap_or_else(|| SocketAddr::from(([127, 0, 0, 1], 8443))),
            certificate: self.cert.clone(),
            fingerprint,
            users: self
                .grants
                .iter()
                .map(|(name, g)| User {
                    name: name.clone(),
                    root: g.root.clone(),
                    role: g.role,
                })
                .collect(),
            password,
        })
    }

    fn listen<H: Host>(&self, host: &Arc<H>) -> Result<Server> {
        use rustls::pki_types::{CertificateDer, PrivateKeyDer, pem::PemObject};
        let bind = self.bind.ok_or_else(|| anyhow::anyhow!("缺少监听地址"))?;
        ensure!(
            !bind.ip().is_unspecified() && bind.port() != 0,
            "请指定具体 IP 和端口"
        );
        let tls = rustls::ServerConfig::builder()
            .with_no_client_auth()
            .with_single_cert(
                vec![CertificateDer::from_pem_slice(self.cert.as_bytes())?],
                PrivateKeyDer::from_pem_slice(self.key.as_bytes())?,
            )?;
        let socket = std::net::TcpListener::bind(bind)?;
        socket.set_nonblocking(true)?;
        let listener = axum_server::from_tcp_rustls(
            socket,
            axum_server::tls_rustls::RustlsConfig::from_config(Arc::new(tls)),
        )?;
        let grants = Grants::default();
        let state = Arc::new(Endpoint {
            host: Arc::downgrade(host),
            grants: grants.clone(),
            bind,
            slots: Arc::new(Semaphore::new(8)),
        });
        let router = axum::Router::new()
            .fallback(http::serve::<H>)
            .with_state(state);
        let handle = axum_server::Handle::new();
        let server = listener.handle(handle.clone());
        let task = tokio::spawn(async move {
            if let Err(e) = server.serve(router.into_make_service()).await {
                eprintln!("WebDAV {bind} 已停止：{e}");
            }
        });
        Ok(Server {
            handle,
            grants,
            task,
        })
    }

    // Called under the host's sync lock. Bind first, expose grants only after
    // the atomic preferences write succeeds. A failed save leaves access intact.
    pub fn configure<H: Host>(
        mut self,
        host: &Arc<H>,
        server: &mut Option<Server>,
        change: Change,
        save: impl FnOnce(Self) -> Result<(), String>,
    ) -> Result<Status> {
        let running = server.as_ref().is_some_and(|s| !s.task.is_finished());
        // Editing credentials must still work when the saved address is
        // offline or another service owns the port.
        let enabling = matches!(change, Change::Enable { .. });
        let mut password = None;
        match change {
            Change::Status => return self.status(running, None),
            Change::Enable { bind } => {
                ensure!(
                    host.available() && host.folder().pending_storage()?.is_none(),
                    "请先恢复仓库并完成重建"
                );
                host.folder().resource_index()?;
                ensure!(!self.grants.is_empty(), "请先添加一个账号");
                if self.bind != Some(bind) {
                    ensure!(!running, "更改地址前请先关闭 WebDAV");
                    let pair = rcgen::generate_simple_self_signed(vec![bind.ip().to_string()])?;
                    self.cert = pair.cert.pem();
                    self.key = pair.signing_key.serialize_pem();
                    self.bind = Some(bind);
                }
                self.enabled = true;
            }
            Change::Disable => self.enabled = false,
            Change::Grant { name, role, root } => {
                ensure!(
                    !name.is_empty()
                        && name.len() <= 64
                        && name
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b)),
                    "账号仅支持 1–64 位英文字母、数字、点、下划线和连字符"
                );
                ensure!(!self.grants.contains_key(&name), "账号已存在，请先撤销");
                if !root.is_empty() {
                    validate(&root)?;
                    ensure!(
                        host.folder()
                            .resource_index()?
                            .get(&root)
                            .is_some_and(|e| e.hash.is_none()),
                        "授权目录不存在"
                    );
                }
                let mut random = [0; 32];
                SystemRandom::new().fill(&mut random)?;
                let secret = URL_SAFE_NO_PAD.encode(random);
                self.grants.insert(
                    name,
                    Grant {
                        role,
                        root,
                        digest: blake3::hash(secret.as_bytes()).to_string(),
                    },
                );
                password = Some(secret);
            }
            Change::Revoke { name } => {
                self.grants.remove(&name);
                if self.grants.is_empty() {
                    self.enabled = false;
                }
            }
        }
        let new = if enabling && !running {
            Some(self.listen(host)?)
        } else {
            None
        };
        let status = self.status(self.enabled && (running || new.is_some()), password)?;
        save(self.clone()).map_err(anyhow::Error::msg)?;
        if !self.enabled {
            *server = None;
        } else {
            if new.is_some() {
                *server = new;
            }
            if let Some(s) = server {
                *s.grants.write().unwrap() = self.grants;
            }
        }
        Ok(status)
    }

    pub fn restore<H: Host>(&self, host: &Arc<H>) -> Result<Option<Server>> {
        if !self.enabled || !host.available() || self.grants.is_empty() {
            return Ok(None);
        }
        let server = self.listen(host)?;
        *server.grants.write().unwrap() = self.grants.clone();
        Ok(Some(server))
    }
}
