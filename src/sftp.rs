//! SFTP-only SSH sessions. Expose an RS3 snapshot, never an OS path or shell.
use crate::{
    catalog,
    folder::resources::{Entry, Mutation},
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
    io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt},
    task::JoinSet,
};

const ID: &str = "org.rustsync.sftp";

#[derive(Serialize, Deserialize)]
struct Config {
    enabled: bool,
    bind: SocketAddr,
    root: String,
    client: String,
    #[serde(default)]
    writable: bool,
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
        #[serde(default)]
        writable: bool,
    },
}

#[derive(Default)]
pub(crate) struct Plugin(Option<Listener>);

struct Listener {
    task: tokio::task::JoinHandle<()>,
    _lease: Arc<()>,
}
impl Drop for Listener {
    fn drop(&mut self) {
        self.task.abort();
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
        self.0.as_ref().is_some_and(|l| !l.task.is_finished())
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
            Change::Enable {
                bind,
                root,
                client,
                writable,
            } => {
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
                    writable,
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
            json!({"enabled":c.enabled,"running":self.0.as_ref().is_some_and(|l|!l.task.is_finished()),
            "bind":c.bind,"root":c.root,"client":c.client,"writable":c.writable,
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
    let lease = Arc::new(());
    let write = c.writable.then(|| Arc::downgrade(&lease));
    Ok(Listener {
        _lease: lease,
        task: tokio::spawn(async move {
            let mut sessions = JoinSet::new();
            loop {
                tokio::select! {
                    _=sessions.join_next(), if !sessions.is_empty()=>{},
                    accepted=listener.accept(), if sessions.len()<16=>{
                        let Ok((stream,_))=accepted else {break};
                        let handler=Ssh{write:write.clone(),host:host.clone(),root:root.clone(),client:client.clone(),channel:None,started:false};
                        let cfg=config.clone();
                        sessions.spawn(async move {
                            if let Ok(Ok((_,session)))=tokio::time::timeout(Duration::from_secs(15),server::start_stream(cfg,stream,handler)).await{
                                let _=session.await;
                            }
                        });
                    }
                }
            }
        }),
    })
}

struct Ssh<H> {
    write: Option<Weak<()>>,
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
                write: self.write.clone(),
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
    write: Option<Weak<()>>,
    host: Weak<H>,
    prefix: String,
    files: BTreeMap<String, Entry>,
    handles: BTreeMap<SftpHandle, (String, Opened)>,
    next: u64,
}
enum Opened {
    Directory(std::vec::IntoIter<String>),
    File(tokio::fs::File, Entry),
    Upload {
        file: tokio::fs::File,
        expected: Option<String>,
        append: bool,
        size: u64,
        failed: bool,
    },
}
type Reply<T> = std::result::Result<T, Code>;
fn path(raw: SftpString) -> Reply<String> {
    let mut parts = Vec::new();
    for part in raw.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop().ok_or(Code::PermissionDenied)?;
            }
            name => {
                catalog::validate_path(name).map_err(|_| Code::PermissionDenied)?;
                parts.push(name);
            }
        }
    }
    Ok(parts.join("/"))
}
fn attrs(e: &Entry, writable: bool) -> FileAttributes {
    let time = e
        .modified
        .and_then(|m| m.duration_since(UNIX_EPOCH).ok())
        .and_then(|t| t.as_secs().try_into().ok());
    FileAttributes {
        size: Some(e.size),
        permissions: Some(
            if e.hash.is_none() { 0o40555 } else { 0o100444 } | if writable { 0o200 } else { 0 },
        ),
        atime: time,
        mtime: time,
        ..Default::default()
    }
}
impl<H: Host> Files<H> {
    async fn commit(&mut self, p: String, expected: Option<String>, action: Mutation) -> Reply<()> {
        let lease = self.write.clone().ok_or(Code::PermissionDenied)?;
        let host = self.host.upgrade().ok_or(Code::ConnectionLost)?;
        let full = format!("{}{p}", self.prefix);
        let entry = tokio::task::spawn_blocking(move || -> anyhow::Result<Entry> {
            let _sync = host.sync_lock().blocking_lock();
            let _gate = host.projection().map(tokio::sync::Mutex::blocking_lock);
            ensure!(
                lease.upgrade().is_some() && host.available(),
                "share closed"
            );
            let folder = host.folder();
            folder.resource_commit(&full, expected.as_deref(), action)?;
            folder
                .resource_index()?
                .remove(&full)
                .ok_or_else(|| anyhow::anyhow!("missing entry"))
        })
        .await
        .map_err(|_| Code::Failure)?
        .map_err(|_| Code::Failure)?;
        self.files.insert(p, entry);
        Ok(())
    }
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
            files: vec![File::new(
                format!("/{p}"),
                attrs(self.entry(&p)?, self.write.is_some()),
            )],
        })
    }
    async fn stat(&mut self, id: u32, raw: SftpString) -> Reply<Attrs> {
        Ok(Attrs {
            id,
            attrs: attrs(self.entry(&path(raw)?)?, self.write.is_some()),
        })
    }
    async fn lstat(&mut self, id: u32, p: SftpString) -> Reply<Attrs> {
        self.stat(id, p).await
    }
    async fn fstat(&mut self, id: u32, h: SftpHandle) -> Reply<Attrs> {
        let (p, opened) = self.handles.get(&h).ok_or(Code::Failure)?;
        if let Opened::Upload { size, .. } = opened {
            return Ok(Attrs {
                id,
                attrs: FileAttributes {
                    size: Some(*size),
                    permissions: Some(0o100644),
                    ..Default::default()
                },
            });
        }
        Ok(Attrs {
            id,
            attrs: attrs(
                match opened {
                    Opened::File(_, entry) => entry,
                    _ => self.entry(p)?,
                },
                self.write.is_some(),
            ),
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
            .map(|k| {
                File::new(
                    k.rsplit('/').next().unwrap(),
                    attrs(&self.files[&k], self.write.is_some()),
                )
            })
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
        if self.handles.len() >= 32 {
            return Err(Code::Failure);
        }
        let p = path(raw)?;
        if flags.contains(OpenFlags::WRITE) {
            if self.write.is_none() || flags.contains(OpenFlags::READ) || p.is_empty() {
                return Err(Code::PermissionDenied);
            }
            let current = self.files.get(&p);
            let parent = p.rsplit_once('/').map_or("", |(dir, _)| dir);
            if self.entry(parent)?.hash.is_some()
                || current.is_some_and(|e| e.hash.is_none())
                || (current.is_some() && flags.contains(OpenFlags::EXCLUDE))
            {
                return Err(Code::Failure);
            }
            if current.is_none() && !flags.contains(OpenFlags::CREATE) {
                return Err(Code::NoSuchFile);
            }
            let (file, size) =
                if let Some(entry) = current.filter(|_| !flags.contains(OpenFlags::TRUNCATE)) {
                    let host = self
                        .host
                        .upgrade()
                        .filter(|h| h.available())
                        .ok_or(Code::ConnectionLost)?;
                    (
                        host.folder()
                            .stage_edit(
                                &format!("{}{p}", self.prefix),
                                entry.hash.as_deref().ok_or(Code::Failure)?,
                            )
                            .await
                            .map_err(|_| Code::Failure)?,
                        entry.size,
                    )
                } else {
                    (tempfile::tempfile().map_err(|_| Code::Failure)?, 0)
                };
            let expected = current.map(|e| e.tag.clone());
            return self.register(
                id,
                p,
                Opened::Upload {
                    file: tokio::fs::File::from_std(file),
                    expected,
                    append: flags.contains(OpenFlags::APPEND),
                    size,
                    failed: false,
                },
            );
        }
        if flags.bits() != OpenFlags::READ.bits() {
            return Err(Code::PermissionDenied);
        }
        let snapshot = self.entry(&p)?.clone();
        let hash = snapshot.hash.as_deref().ok_or(Code::NoSuchFile)?;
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
        self.register(
            id,
            p,
            Opened::File(tokio::fs::File::from_std(file), snapshot),
        )
    }
    async fn read(&mut self, id: u32, h: SftpHandle, offset: u64, len: u32) -> Reply<Data> {
        let Some((_, Opened::File(file, snapshot))) = self.handles.get_mut(&h) else {
            return Err(Code::Failure);
        };
        if offset >= snapshot.size {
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
        let (p, opened) = self.handles.remove(&h).ok_or(Code::Failure)?;
        if let Opened::Upload {
            mut file,
            expected,
            failed,
            ..
        } = opened
        {
            if failed {
                return Err(Code::Failure);
            }
            file.flush().await.map_err(|_| Code::Failure)?;
            self.commit(p, expected, Mutation::Put(file.into_std().await))
                .await?;
        }
        Ok(success(id))
    }
    async fn mkdir(&mut self, id: u32, raw: SftpString, _: FileAttributes) -> Reply<Status> {
        let p = path(raw)?;
        if p.is_empty() || self.files.contains_key(&p) {
            return Err(Code::Failure);
        }
        self.commit(p, None, Mutation::Mkdir).await?;
        Ok(success(id))
    }
    async fn write(&mut self, id: u32, h: SftpHandle, offset: u64, data: Vec<u8>) -> Reply<Status> {
        let Some((
            _,
            Opened::Upload {
                file,
                size,
                failed,
                append,
                ..
            },
        )) = self.handles.get_mut(&h)
        else {
            return Err(Code::PermissionDenied);
        };
        let start = if *append { *size } else { offset };
        // Never commit a partial upload after a failed write.
        if *failed
            || start > *size
            || file.seek(std::io::SeekFrom::Start(start)).await.is_err()
            || file.write_all(&data).await.is_err()
        {
            *failed = true;
            return Err(Code::Failure);
        }
        *size = (*size).max(start + data.len() as u64);
        Ok(success(id))
    }
}
fn success(id: u32) -> Status {
    Status {
        id,
        status_code: Code::Ok,
        error_message: String::new(),
        language_tag: String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{FolderReplica, Receiver};
    use russh_sftp::server::Handler;
    use tokio::sync::Mutex;

    struct Repo(FolderReplica, Mutex<()>);
    impl Host for Repo {
        fn folder(&self) -> &FolderReplica {
            &self.0
        }
        fn sync_lock(&self) -> &Mutex<()> {
            &self.1
        }
        fn available(&self) -> bool {
            true
        }
    }

    #[tokio::test]
    async fn incomplete_failed_stale_and_revoked_uploads_do_not_publish() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let device = Receiver::open_device(&tmp.path().join("device"))?;
        let dir = tmp.path().join("repo");
        std::fs::create_dir(&dir)?;
        let folder = FolderReplica::open(&device, &dir)?;
        folder.initialize_files()?;
        folder.create_repository().await?;
        let repo = Arc::new(Repo(folder, Mutex::new(())));
        let lease = Arc::new(());
        let mut session = Files {
            host: Arc::downgrade(&repo),
            write: Some(Arc::downgrade(&lease)),
            prefix: String::new(),
            handles: BTreeMap::new(),
            next: 0,
            files: BTreeMap::from([(
                String::new(),
                Entry {
                    tag: String::new(),
                    hash: None,
                    size: 0,
                    modified: None,
                },
            )]),
        };
        let mut handles = Vec::new();
        for name in ["dropped", "failed", "race", "race", "revoked"] {
            let h = session
                .open(
                    1,
                    name.into(),
                    OpenFlags::WRITE | OpenFlags::CREATE,
                    FileAttributes::default(),
                )
                .await
                .unwrap()
                .handle;
            session
                .write(2, h.clone(), 0, vec![handles.len() as u8])
                .await
                .unwrap();
            assert!(!dir.join(name).exists());
            handles.push(h);
        }
        assert!(
            session
                .write(3, handles[1].clone(), 5, vec![9])
                .await
                .is_err()
        );
        assert!(session.close(4, handles[1].clone()).await.is_err());
        session.close(5, handles[2].clone()).await.unwrap();
        assert!(session.close(6, handles[3].clone()).await.is_err());
        // An existing reader must finish its snapshot even after a shorter upload.
        let reader = session
            .open(8, "race".into(), OpenFlags::READ, FileAttributes::default())
            .await
            .unwrap()
            .handle;
        let truncate = session
            .open(
                9,
                "race".into(),
                OpenFlags::WRITE | OpenFlags::TRUNCATE,
                FileAttributes::default(),
            )
            .await
            .unwrap()
            .handle;
        session.close(10, truncate).await.unwrap();
        assert_eq!(
            session.fstat(11, reader.clone()).await.unwrap().attrs.size,
            Some(1)
        );
        assert_eq!(session.read(12, reader, 0, 1).await.unwrap().data, [2]);
        drop(lease);
        assert!(session.close(7, handles[4].clone()).await.is_err());
        drop(session);
        for name in ["dropped", "failed", "revoked"] {
            assert!(!dir.join(name).exists());
        }
        assert!(std::fs::read(dir.join("race"))?.is_empty());
        Ok(())
    }
}
