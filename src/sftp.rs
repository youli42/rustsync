//! SFTP-only SSH sessions. Expose an RS3 snapshot, never an OS path or shell.
use crate::{
    catalog,
    folder::resources::Entry,
    services::{self, Host},
};
use anyhow::{Result, ensure};
use russh::{
    Channel, ChannelId,
    keys::{Algorithm, HashAlg, PrivateKey, PublicKey, ssh_key::LineEnding},
    server::{self, Auth, ChannelOpenHandle, Msg, Session, VerifiedPublicKey},
};
use russh_sftp::protocol::{
    Attrs, Data, File, FileAttributes, Handle, Name, OpenFlags, SftpHandle, SftpString, Status,
    StatusCode as Code,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    net::SocketAddr,
    sync::{Arc, Weak},
    time::{Duration, UNIX_EPOCH},
};
use tokio::{
    io::{AsyncReadExt, AsyncSeekExt},
    task::JoinSet,
};

const ID: &str = "org.rustsync.sftp";

#[derive(Serialize, Deserialize)]
struct Config {
    enabled: bool,
    bind: SocketAddr,
    root: String,
    client: String,
    host_key: String,
}

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "lowercase", deny_unknown_fields)]
enum Change {
    Status,
    Disable,
    Enable {
        bind: SocketAddr,
        root: String,
        client: String,
    },
}

#[derive(Default)]
pub(crate) struct Plugin(Option<Listener>);

struct Listener(tokio::task::JoinHandle<()>);
impl Drop for Listener {
    fn drop(&mut self) {
        self.0.abort();
    }
}

impl<H: Host> services::Service<H> for Plugin {
    fn descriptor(&self) -> services::Descriptor {
        services::Descriptor {
            id: ID,
            name: "SFTP",
            api_version: 1,
        }
    }
    fn stop(&mut self) {
        self.0.take();
    }
    fn running(&self) -> bool {
        self.0.as_ref().is_some_and(|l| !l.0.is_finished())
    }
    fn configured(&self, c: &Value) -> bool {
        c["enabled"] == true
    }
    fn restore(&mut self, host: &Arc<H>, value: &Value) -> Result<()> {
        let config: Config = serde_json::from_value(value.clone())?;
        if config.enabled && host.available() {
            self.0 = Some(listen(host, &config, None)?);
        }
        Ok(())
    }
    fn command(
        &mut self,
        host: &Arc<H>,
        config: Option<&Value>,
        change: Value,
        save: services::Save<'_>,
    ) -> Result<Value> {
        let mut current: Option<Config> =
            config.cloned().map(serde_json::from_value).transpose()?;
        match serde_json::from_value(change)? {
            Change::Status => {}
            Change::Disable => {
                if let Some(c) = current.as_mut() {
                    c.enabled = false;
                    save(serde_json::to_value(c)?).map_err(anyhow::Error::msg)?;
                }
                self.0.take();
            }
            Change::Enable { bind, root, client } => {
                ensure!(self.0.is_none(), "请先关闭现有共享");
                ensure!(host.available(), "请先恢复仓库同步");
                let host_key = match current {
                    Some(c) => c.host_key,
                    None => PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519)?
                        .to_openssh(LineEnding::LF)?
                        .to_string(),
                };
                let c = Config {
                    enabled: true,
                    bind,
                    root,
                    client,
                    host_key,
                };
                self.0 = Some(listen(host, &c, Some(save))?);
                current = Some(c);
            }
        }
        let Some(c) = current else {
            return Ok(json!({"enabled":false,"bind":"127.0.0.1:2222"}));
        };
        let key = PrivateKey::from_openssh(&c.host_key)?;
        Ok(
            json!({"enabled":c.enabled,"running":self.0.as_ref().is_some_and(|l|!l.0.is_finished()),
            "bind":c.bind,"root":c.root,"client":c.client,
            "fingerprint":key.public_key().fingerprint(HashAlg::Sha256).to_string()}),
        )
    }
}

fn listen<H: Host>(
    host: &Arc<H>,
    c: &Config,
    save: Option<services::Save<'_>>,
) -> Result<Listener> {
    ensure!(
        !c.bind.ip().is_unspecified() && c.bind.port() != 0,
        "请指定具体 IP 和端口"
    );
    let client = PublicKey::from_openssh(c.client.trim())
        .map_err(|_| anyhow::anyhow!("请粘贴完整的 OpenSSH Ed25519 公钥"))?;
    ensure!(
        client.algorithm() == Algorithm::Ed25519,
        "仅支持 Ed25519 公钥"
    );
    let root = c.root.clone();
    if !root.is_empty() {
        catalog::validate_path(&root)?;
        ensure!(
            host.folder()
                .resource_index()?
                .get(&root)
                .is_some_and(|e| e.hash.is_none()),
            "共享目录不存在"
        );
    }
    let config = Arc::new(server::Config {
        keys: vec![PrivateKey::from_openssh(&c.host_key)?],
        methods: russh::MethodSet::from(&[russh::MethodKind::PublicKey][..]),
        inactivity_timeout: Some(Duration::from_secs(120)),
        max_auth_attempts: 5,
        ..Default::default()
    });
    let socket = std::net::TcpListener::bind(c.bind)?;
    socket.set_nonblocking(true)?;
    let listener = tokio::net::TcpListener::from_std(socket)?;
    if let Some(save) = save {
        save(serde_json::to_value(c)?).map_err(anyhow::Error::msg)?;
    }
    let host = Arc::downgrade(host);
    Ok(Listener(tokio::spawn(async move {
        let mut sessions = JoinSet::new();
        loop {
            tokio::select! {
                _=sessions.join_next(), if !sessions.is_empty()=>{},
                accepted=listener.accept(), if sessions.len()<16=>{
                    let Ok((stream,_))=accepted else {break};
                    let handler=Ssh{host:host.clone(),root:root.clone(),client:client.clone(),channel:None,started:false};
                    let cfg=config.clone();
                    sessions.spawn(async move {
                        if let Ok(Ok((_,session)))=tokio::time::timeout(Duration::from_secs(15),server::start_stream(cfg,stream,handler)).await{
                            let _=session.await;
                        }
                    });
                }
            }
        }
    })))
}

struct Ssh<H> {
    host: Weak<H>,
    root: String,
    client: PublicKey,
    channel: Option<Channel<Msg>>,
    started: bool,
}
impl<H: Host> server::Handler for Ssh<H> {
    type Error = anyhow::Error;
    async fn auth_publickey(&mut self, user: &str, key: VerifiedPublicKey<'_>) -> Result<Auth> {
        Ok(
            if user == "rustsync"
                && key.public_key.key_data() == self.client.key_data()
                && self.host.upgrade().is_some_and(|h| h.available())
            {
                Auth::Accept
            } else {
                Auth::reject()
            },
        )
    }
    async fn channel_open_session(
        &mut self,
        channel: Channel<Msg>,
        reply: ChannelOpenHandle,
        _: &mut Session,
    ) -> Result<()> {
        if !self.started && self.channel.is_none() {
            self.channel = Some(channel);
            reply.accept().await;
        }
        Ok(())
    }
    async fn channel_eof(&mut self, id: ChannelId, session: &mut Session) -> Result<()> {
        session.close(id)?;
        Ok(())
    }
    async fn shell_request(&mut self, id: ChannelId, s: &mut Session) -> Result<()> {
        s.channel_failure(id)?;
        Ok(())
    }
    async fn exec_request(&mut self, id: ChannelId, _: &[u8], s: &mut Session) -> Result<()> {
        s.channel_failure(id)?;
        Ok(())
    }
    async fn subsystem_request(
        &mut self,
        id: ChannelId,
        name: &str,
        s: &mut Session,
    ) -> Result<()> {
        if name != "sftp" || self.channel.as_ref().is_none_or(|ch| ch.id() != id) {
            s.channel_failure(id)?;
            return Ok(());
        }
        let host = self
            .host
            .upgrade()
            .filter(|h| h.available())
            .ok_or_else(|| anyhow::anyhow!("仓库已关闭"))?;
        let entries = tokio::task::spawn_blocking(move || host.folder().resource_index()).await??;
        let prefix = if self.root.is_empty() {
            String::new()
        } else {
            format!("{}/", self.root)
        };
        let mut files = BTreeMap::new();
        for (path, entry) in entries {
            if let Some(relative) = path.strip_prefix(&prefix)
                && catalog::validate_path(relative).is_ok()
            {
                files.insert(relative.to_owned(), entry);
            }
        }
        files.insert(
            String::new(),
            Entry {
                tag: String::new(),
                hash: None,
                size: 0,
                modified: None,
            },
        );
        self.started = true;
        s.channel_success(id)?;
        russh_sftp::server::run(
            self.channel.take().unwrap().into_stream(),
            Files {
                host: self.host.clone(),
                prefix,
                files,
                handles: BTreeMap::new(),
                next: 0,
            },
        )
        .await;
        Ok(())
    }
}

struct Files<H> {
    host: Weak<H>,
    prefix: String,
    files: BTreeMap<String, Entry>,
    handles: BTreeMap<SftpHandle, (String, Opened)>,
    next: u64,
}
enum Opened {
    Directory(std::vec::IntoIter<String>),
    File(tokio::fs::File),
}
type Reply<T> = std::result::Result<T, Code>;
fn path(raw: SftpString) -> Reply<String> {
    let mut parts = Vec::new();
    for part in raw.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            name => {
                catalog::validate_path(name).map_err(|_| Code::PermissionDenied)?;
                parts.push(name);
            }
        }
    }
    Ok(parts.join("/"))
}
fn attrs(e: &Entry) -> FileAttributes {
    let time = e
        .modified
        .and_then(|m| m.duration_since(UNIX_EPOCH).ok())
        .and_then(|t| t.as_secs().try_into().ok());
    FileAttributes {
        size: Some(e.size),
        permissions: Some(if e.hash.is_none() { 0o40555 } else { 0o100444 }),
        atime: time,
        mtime: time,
        ..Default::default()
    }
}
impl<H: Host> Files<H> {
    fn entry(&self, name: &str) -> Reply<&Entry> {
        self.files.get(name).ok_or(Code::NoSuchFile)
    }
    fn register(&mut self, id: u32, name: String, opened: Opened) -> Reply<Handle> {
        if self.handles.len() >= 32 {
            return Err(Code::Failure);
        }
        self.next += 1;
        let handle = SftpHandle::from(self.next.to_string());
        self.handles.insert(handle.clone(), (name, opened));
        Ok(Handle { id, handle })
    }
}
impl<H: Host> russh_sftp::server::Handler for Files<H> {
    type Error = Code;
    fn unimplemented(&self) -> Code {
        Code::OpUnsupported
    }
    async fn realpath(&mut self, id: u32, raw: SftpString) -> Reply<Name> {
        let p = path(raw)?;
        Ok(Name {
            id,
            files: vec![File::new(format!("/{p}"), attrs(self.entry(&p)?))],
        })
    }
    async fn stat(&mut self, id: u32, raw: SftpString) -> Reply<Attrs> {
        Ok(Attrs {
            id,
            attrs: attrs(self.entry(&path(raw)?)?),
        })
    }
    async fn lstat(&mut self, id: u32, p: SftpString) -> Reply<Attrs> {
        self.stat(id, p).await
    }
    async fn fstat(&mut self, id: u32, h: SftpHandle) -> Reply<Attrs> {
        let (p, _) = self.handles.get(&h).ok_or(Code::Failure)?;
        Ok(Attrs {
            id,
            attrs: attrs(self.entry(p)?),
        })
    }
    async fn opendir(&mut self, id: u32, raw: SftpString) -> Reply<Handle> {
        let p = path(raw)?;
        if self.entry(&p)?.hash.is_some() {
            return Err(Code::NoSuchFile);
        }
        let children = self
            .files
            .keys()
            .filter(|k| !k.is_empty() && k.rsplit_once('/').map_or("", |(dir, _)| dir) == p)
            .cloned()
            .collect::<Vec<_>>();
        self.register(id, p, Opened::Directory(children.into_iter()))
    }
    async fn readdir(&mut self, id: u32, h: SftpHandle) -> Reply<Name> {
        let Some((_, Opened::Directory(children))) = self.handles.get_mut(&h) else {
            return Err(Code::Failure);
        };
        let files: Vec<_> = children
            .take(64)
            .map(|k| File::new(k.rsplit('/').next().unwrap(), attrs(&self.files[&k])))
            .collect();
        if files.is_empty() {
            return Err(Code::Eof);
        }
        Ok(Name { id, files })
    }
    async fn open(
        &mut self,
        id: u32,
        raw: SftpString,
        flags: OpenFlags,
        _: FileAttributes,
    ) -> Reply<Handle> {
        if flags.bits() != OpenFlags::READ.bits() || self.handles.len() >= 32 {
            return Err(Code::PermissionDenied);
        }
        let p = path(raw)?;
        let hash = self.entry(&p)?.hash.as_deref().ok_or(Code::NoSuchFile)?;
        let host = self
            .host
            .upgrade()
            .filter(|h| h.available())
            .ok_or(Code::ConnectionLost)?;
        let file = host
            .folder()
            .stage_edit(&format!("{}{p}", self.prefix), hash)
            .await
            .map_err(|_| Code::Failure)?;
        self.register(id, p, Opened::File(tokio::fs::File::from_std(file)))
    }
    async fn read(&mut self, id: u32, h: SftpHandle, offset: u64, len: u32) -> Reply<Data> {
        let Some((p, Opened::File(file))) = self.handles.get_mut(&h) else {
            return Err(Code::Failure);
        };
        if offset >= self.files[p].size {
            return Err(Code::Eof);
        }
        let mut data = vec![0; len.min(65536) as usize];
        file.seek(std::io::SeekFrom::Start(offset))
            .await
            .map_err(|_| Code::Failure)?;
        let n = file.read(&mut data).await.map_err(|_| Code::Failure)?;
        if n == 0 {
            return Err(Code::Eof);
        }
        data.truncate(n);
        Ok(Data { id, data })
    }
    async fn close(&mut self, id: u32, h: SftpHandle) -> Reply<Status> {
        self.handles.remove(&h).ok_or(Code::Failure)?;
        Ok(Status {
            id,
            status_code: Code::Ok,
            error_message: String::new(),
            language_tag: String::new(),
        })
    }
}
