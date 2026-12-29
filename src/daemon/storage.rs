use super::*;
pub(super) mod picker;
use serde_json::{Value, json};
use std::io::{Read, Write};
use std::sync::atomic::{AtomicU64, Ordering};

const GIB: u64 = 1 << 30;
// One daemon per process. Existing repositories see changes immediately.
static RESERVE: AtomicU64 = AtomicU64::new(3);

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Settings {
    pub disk: PathBuf,
    pub directory: PathBuf,
    pub reserve_gib: u64,
    marker: String,
}

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Volume {
    root: PathBuf,
    marker: String,
}

fn mount_path(raw: &str) -> PathBuf {
    raw.replace("\\040", " ")
        .replace("\\011", "\t")
        .replace("\\012", "\n")
        .replace("\\134", "\\")
        .into()
}

struct Mounts(BTreeMap<PathBuf, String>);
impl Mounts {
    fn read() -> Result<Self, String> {
        let bytes = fs::read("/proc/self/mountinfo").map_err(message)?;
        let table = String::from_utf8_lossy(&bytes);
        Ok(Self(
            table
                .lines()
                .filter_map(|line| {
                    let (fields, fs) = line.split_once(" - ")?;
                    Some((
                        mount_path(fields.split_whitespace().nth(4)?),
                        fs.split_whitespace().nth(1)?.to_owned(),
                    ))
                })
                .collect(),
        ))
    }

    fn disks(&self, root: &Path) -> Vec<PathBuf> {
        let base = root.join(".disks");
        let mut disks = vec![root.to_owned()];
        disks.extend(
            self.0
                .keys()
                .filter(|p| p.parent() == Some(base.as_path()))
                .map(|p| p.join("rustsync")),
        );
        disks
    }

    fn check(&self, root: &Path, dir: &Path) -> Result<(), String> {
        if self
            .0
            .keys()
            .any(|m| m != root && m.starts_with(root) && (dir.starts_with(m) || m.starts_with(dir)))
        {
            return Err("共享不能跨越挂载点".into());
        }
        Ok(())
    }
}

pub(super) fn available(d: &Desktop, disk: &Path) -> Result<bool, String> {
    Ok(Mounts::read()?.disks(&d.root).iter().any(|p| p == disk))
}
pub(super) fn relative(path: &Path) -> Result<(), String> {
    let name = path.to_str().ok_or("目录名必须为 UTF-8")?;
    if name.split('/').any(|part| {
        part.trim().is_empty()
            || part.starts_with('.')
            || part.contains(['\\', ':'])
            || part.chars().any(char::is_control)
    }) {
        return Err("请输入相对目录，例如 photos/2026，不能包含隐藏目录或 ..".into());
    }
    Ok(())
}

fn real_dir(dir: &Path) -> Result<(), String> {
    if !dir.symlink_metadata().map_err(message)?.is_dir()
        || dir.canonicalize().map_err(message)? != dir
    {
        return Err("目录不可用或包含符号链接".into());
    }
    Ok(())
}

fn marker(root: &Path, create: bool) -> Result<String, String> {
    real_dir(root)?;
    let path = root.join(".rustsync-volume");
    if create && !path.try_exists().map_err(message)? {
        let mut bytes = [0u8; 32];
        fs::File::open("/dev/urandom")
            .and_then(|mut f| f.read_exact(&mut bytes))
            .map_err(message)?;
        let mut temp = tempfile::NamedTempFile::new_in(root).map_err(message)?;
        temp.write_all(blake3::hash(&bytes).to_hex().as_bytes())
            .map_err(message)?;
        temp.as_file().sync_all().map_err(message)?;
        temp.persist_noclobber(&path).map_err(message)?;
    }
    let meta = path.symlink_metadata().map_err(message)?;
    if !meta.is_file() || meta.len() != 64 {
        return Err("存储标识异常".into());
    }
    fs::read_to_string(path).map_err(message)
}

fn space(dir: &Path, additional: u64) -> Result<(), String> {
    let min = RESERVE.load(Ordering::Relaxed);
    if free_bytes(dir)? < min.saturating_mul(GIB).saturating_add(additional) {
        return Err(format!("磁盘空间不足，需另外保留 {min} GiB，暂停本次操作"));
    }
    Ok(())
}

impl Volume {
    pub fn verify_directory(&self, dir: &Path) -> Result<(), String> {
        let rel = dir.strip_prefix(&self.root).map_err(message)?;
        relative(rel)?;
        if marker(&self.root, false).as_ref() != Ok(&self.marker) {
            return Err("存储盘离线或标识发生变化".into());
        }
        Mounts::read()?.check(&self.root, dir)?;
        real_dir(dir)
    }

    pub fn verify(&self, dir: &Path, write: bool) -> Result<(), String> {
        self.verify_directory(dir)?;
        real_dir(&dir.join(".RustSync"))?;
        if write {
            space(dir, 0)?;
        }
        Ok(())
    }
}

impl Desktop {
    pub(super) fn volume(&self, dir: &Path) -> Result<Volume, String> {
        let root = Mounts::read()?
            .disks(&self.root)
            .into_iter()
            .rev()
            .find(|disk| dir.starts_with(disk))
            .ok_or("未找到存储盘")?;
        let volume = Volume {
            marker: marker(&root, false)?,
            root,
        };
        volume.verify(dir, false)?;
        Ok(volume)
    }

    pub(super) fn destination(
        &self,
        path: &Path,
        default: bool,
        new_only: bool,
    ) -> Result<PathBuf, String> {
        let mounts = Mounts::read()?;
        let settings = self.preferences.lock().unwrap().location.clone();
        let dir = if path.is_absolute() {
            path.to_owned()
        } else {
            relative(path)?;
            match &settings {
                Some(v) => {
                    if marker(&v.disk, false).as_ref() != Ok(&v.marker) {
                        return Err("默认存储盘已离线或已更换".into());
                    }
                    v.disk.join(&v.directory).join(path)
                }
                None => self.root.join(path),
            }
        };
        let root = mounts
            .disks(&self.root)
            .into_iter()
            .rev()
            .find(|disk| dir.starts_with(disk))
            .ok_or("请选择已挂载的存储盘")?;
        let rel = dir.strip_prefix(&root).map_err(message)?;
        if !default || !rel.as_os_str().is_empty() {
            relative(rel)?;
        }
        if !default {
            self.check_overlap(&dir)?;
            mounts.check(&root, &dir)?;
            if settings
                .as_ref()
                .is_some_and(|v| v.disk.join(&v.directory).starts_with(&dir))
            {
                return Err("共享不能包含默认存储目录".into());
            }
            space(&root, 0)?;
        } else {
            let prefs = self.preferences.lock().unwrap();
            if prefs
                .repositories
                .values()
                .map(|c| &c.directory)
                .chain(prefs.pending.values().map(|j| &j.directory))
                .any(|p| dir.starts_with(p))
            {
                return Err("默认位置不能位于已有共享内".into());
            }
        }
        real_dir(&root)?;
        let mut current = root.clone();
        for component in rel {
            current.push(component);
            if mounts.0.contains_key(&current) {
                return Err("禁止跨挂载点".into());
            }
            if new_only && current == dir {
                break;
            }
            match fs::create_dir(&current) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => real_dir(&current)?,
                Err(e) => return Err(message(e)),
            }
            if (default || current != dir)
                && current.join(".RustSync").try_exists().map_err(message)?
            {
                return Err("不能使用仓库内部目录".into());
            }
        }
        marker(&root, true)?;
        Ok(dir)
    }

    pub(super) fn storage_status(&self) -> Result<Value, String> {
        let mounts = Mounts::read()?;
        let settings = self.preferences.lock().unwrap().location.clone();
        let mut disks = vec![];
        for root in mounts.disks(&self.root) {
            let mount = mounts
                .0
                .keys()
                .filter(|p| root.starts_with(p))
                .max_by_key(|p| p.components().count());
            let path = mount.ok_or("无法读取挂载点")?;
            let stat = rustix::fs::statvfs(path).map_err(message)?;
            let writable = real_dir(&root).is_ok()
                && rustix::fs::access(
                    &root,
                    rustix::fs::Access::WRITE_OK | rustix::fs::Access::EXEC_OK,
                )
                .is_ok();
            disks.push(json!({"root":root,"mount":path,"source":mounts.0[path],"writable":writable,
                "total":stat.f_blocks.saturating_mul(stat.f_frsize),"free":stat.f_bavail.saturating_mul(stat.f_frsize)}));
        }
        let (disk, directory) = settings
            .as_ref()
            .map(|v| (&v.disk, v.directory.as_path()))
            .unwrap_or((&self.root, Path::new("")));
        let online = disks
            .iter()
            .any(|d| d["root"] == json!(disk) && d["writable"] == true)
            && settings
                .as_ref()
                .is_none_or(|v| marker(disk, false).as_ref() == Ok(&v.marker));
        Ok(
            json!({"disks":disks,"disk":disk,"directory":directory,"online":online,"reserve":RESERVE.load(Ordering::Relaxed),"base":self.root.join(".disks")}),
        )
    }

    pub(super) async fn set_location(
        &self,
        disk: PathBuf,
        directory: PathBuf,
        reserve_gib: u64,
    ) -> Result<(), String> {
        let _guard = self.folder_changes.lock().await;
        if !Mounts::read()?.disks(&self.root).contains(&disk) || reserve_gib > u64::MAX / GIB {
            return Err("存储盘或预留空间无效".into());
        }
        if !directory.as_os_str().is_empty() {
            relative(&directory)?;
        }
        let dir = self.destination(&disk.join(&directory), true, false)?;
        tempfile::tempfile_in(dir).map_err(message)?;
        let marker = marker(&disk, false)?;
        self.save(|p| {
            p.location = Some(Settings {
                disk,
                directory,
                reserve_gib,
                marker,
            })
        })?;
        RESERVE.store(reserve_gib, Ordering::Relaxed);
        Ok(())
    }
}

pub(super) fn init(prefs: &Preferences) {
    if let Some(v) = &prefs.location {
        RESERVE.store(v.reserve_gib, Ordering::Relaxed);
    }
}

// Stage on the destination volume. Compare contents before publishing, and
// keep the source intact even after a successful configuration switch.
fn copy_tree(src: &Path, dst: &Path) -> Result<(), String> {
    for item in fs::read_dir(src).map_err(message)? {
        let item = item.map_err(message)?;
        let kind = item.file_type().map_err(message)?;
        let to = dst.join(item.file_name());
        if kind.is_dir() {
            fs::create_dir(&to).map_err(message)?;
            copy_tree(&item.path(), &to)?;
        } else if kind.is_file() {
            space(dst, item.metadata().map_err(message)?.len())?;
            fs::copy(item.path(), &to).map_err(message)?;
            fs::File::open(&to)
                .and_then(|f| f.sync_all())
                .map_err(message)?;
        } else {
            return Err("不能迁移包含链接或特殊文件的共享".into());
        }
    }
    Ok(())
}

fn digest(dir: &Path) -> Result<blake3::Hash, String> {
    let mut entries = fs::read_dir(dir)
        .map_err(message)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(message)?;
    entries.sort_by_key(|e| e.file_name());
    let mut hash = blake3::Hasher::new();
    for e in entries {
        let kind = e.file_type().map_err(message)?;
        hash.update(e.file_name().as_encoded_bytes())
            .update(&[0, kind.is_dir() as u8]);
        let child = if kind.is_dir() {
            digest(&e.path())?
        } else if kind.is_file() {
            blake3::Hasher::new()
                .update_reader(fs::File::open(e.path()).map_err(message)?)
                .map_err(message)?
                .finalize()
        } else {
            return Err("迁移期间文件发生变化".into());
        };
        hash.update(child.as_bytes());
    }
    Ok(hash.finalize())
}

pub(super) async fn migrate(
    d: &Desktop,
    device: &Receiver,
    id: String,
    dir: PathBuf,
) -> Result<(), String> {
    let _guard = d.folder_changes.lock().await;
    let repo = d.repository(&id).await?;
    let _sync = repo.sync.lock().await;
    let _policy = repo.policy_changes.lock().await;
    if !repo.paused() {
        return Err("迁移前请先暂停共享".into());
    }
    let directory = d.destination(&dir, false, true)?;
    if directory.try_exists().map_err(message)? {
        return Err("请选择尚不存在的目标目录".into());
    }
    let src = repo.folder.directory.clone();
    let target = directory.clone();
    let stage = async_runtime::spawn_blocking(move || -> Result<_, String> {
        let stage = tempfile::tempdir_in(target.parent().unwrap()).map_err(message)?;
        copy_tree(&src, stage.path())?;
        if digest(&src)? != digest(stage.path())? {
            return Err("迁移校验失败，请停止写入后重试".into());
        }
        Ok(stage)
    })
    .await
    .map_err(message)??;
    repo.config.volume.verify(&repo.folder.directory, false)?;
    rustix::fs::renameat_with(
        rustix::fs::CWD,
        stage.path(),
        rustix::fs::CWD,
        &directory,
        rustix::fs::RenameFlags::NOREPLACE,
    )
    .map_err(message)?;
    let volume = d.volume(&directory)?;
    let folder = FolderReplica::restore_async(device, &directory, Some(&repo.config.pairing))
        .await
        .map_err(message)?;
    let pairing = repo.config.pairing.clone();
    if folder.repository_pairing().map_err(message)?.as_ref() != Some(&pairing) {
        return Err("目标仓库身份校验失败".into());
    }
    let config = RepositoryConfig {
        directory,
        pairing,
        volume,
    };
    let mut repos = d.repositories.lock().await;
    d.save(|p| {
        p.repositories.insert(id.clone(), config.clone());
    })?;
    repos.insert(id, Arc::new(Repository::with_pause(folder, config, true)));
    Ok(())
}
