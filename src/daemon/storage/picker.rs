//! Read-only navigation and explicit, single-component directory creation.
use super::*;
use cap_std::fs::Dir;
use rustix::fs::{Access, AtFlags, Mode, OFlags, ResolveFlags, accessat, openat2};

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Purpose {
    Start,
    Join,
    Default,
    Migrate,
}

#[derive(Deserialize)]
pub(in crate::daemon) struct Request {
    disk: Option<PathBuf>,
    directory: PathBuf,
    purpose: Purpose,
    name: Option<String>,
}

fn open_child(parent: &Dir, name: &Path) -> Result<Dir, String> {
    let fd = openat2(
        parent,
        name,
        OFlags::DIRECTORY | OFlags::RDONLY | OFlags::CLOEXEC,
        Mode::empty(),
        ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS | ResolveFlags::NO_XDEV,
    )
    .map_err(|e| format!("无法进入目录（检查权限或挂载点）：{e}"))?;
    let dir = Dir::from_std_file(fd.into());
    if dir.try_exists(".RustSync").map_err(message)? {
        return Err("仓库目录不可进入".into());
    }
    Ok(dir)
}

fn writable(dir: &Dir) -> bool {
    accessat(
        dir,
        ".",
        Access::WRITE_OK | Access::EXEC_OK,
        AtFlags::empty(),
    )
    .is_ok()
}

pub(in crate::daemon) async fn browse(
    d: &Desktop,
    request: Request,
    create: bool,
) -> Result<Value, String> {
    let _guard = d.folder_changes.lock().await;
    let root = d.root.clone();
    let prefs = d.preferences.lock().unwrap().clone();
    async_runtime::spawn_blocking(move || execute(&root, &prefs, request, create))
        .await
        .map_err(message)?
}

fn execute(
    root: &Path,
    prefs: &Preferences,
    request: Request,
    create: bool,
) -> Result<Value, String> {
    let Request {
        disk,
        directory,
        purpose,
        name,
    } = request;
    let mounts = Mounts::read()?;
    let default = prefs.location.as_ref();
    let (disk, base) = match (disk, default) {
        (Some(disk), _) => (disk, PathBuf::new()),
        (None, Some(settings)) => {
            if marker(&settings.disk, false).as_ref() != Ok(&settings.marker) {
                return Err("默认存储盘已离线或已更换".into());
            }
            (settings.disk.clone(), settings.directory.clone())
        }
        (None, None) => (root.to_owned(), PathBuf::new()),
    };
    if !mounts.disks(root).contains(&disk) {
        return Err("所选存储盘不可用".into());
    }
    if !directory.as_os_str().is_empty() {
        relative(&directory)?;
    }
    real_dir(&disk)?;
    let used: Vec<_> = prefs
        .repositories
        .values()
        .map(|r| &r.directory)
        .chain(prefs.pending.values().map(|p| &p.directory))
        .collect();
    let inside = |p: &Path| used.iter().any(|other| p.starts_with(other));
    let mut path = disk.clone();
    let mut dir = Dir::open_ambient_dir(&disk, cap_std::ambient_authority()).map_err(message)?;
    for part in base.join(&directory).iter() {
        path.push(part);
        if inside(&path) {
            return Err("目录已被共享使用".into());
        }
        dir = open_child(&dir, Path::new(part))?;
    }
    if create {
        let name = name.ok_or("请输入文件夹名称")?;
        relative(Path::new(&name))?;
        if name.contains('/') || name.trim() != name {
            return Err("请输入单个文件夹名称".into());
        }
        if !writable(&dir) || used.iter().any(|p| p.starts_with(path.join(&name))) {
            return Err("目标目录不可写或已被共享占用".into());
        }
        dir.create_dir(&name).map_err(|e| {
            if e.kind() == std::io::ErrorKind::AlreadyExists {
                "同名文件或目录已存在".to_owned()
            } else {
                message(e)
            }
        })?;
        return Ok(Value::Null);
    }
    let reason = |p: &Path, dir: &Dir| -> Option<String> {
        if !writable(dir) {
            return Some("只读".into());
        }
        if matches!(purpose, Purpose::Start | Purpose::Join) {
            if p == disk || default.is_some_and(|s| s.disk.join(&s.directory).starts_with(p)) {
                return Some("请选择子目录".into());
            }
            if used.iter().any(|other| other.starts_with(p)) {
                return Some("包含已有共享".into());
            }
            if let Err(error) = mounts.check(&disk, p) {
                return Some(error);
            }
        }
        None
    };
    let mut entries = Vec::new();
    for entry in dir.entries().map_err(message)? {
        let entry = entry.map_err(message)?;
        let Some(name) = entry.file_name().into_string().ok() else {
            continue;
        };
        if relative(Path::new(&name)).is_err()
            || name.trim() != name
            || !entry.file_type().map_err(message)?.is_dir()
        {
            continue;
        }
        let child = path.join(&name);
        let (enter, note) = if inside(&child) {
            (false, Some("已被共享使用".to_owned()))
        } else {
            match open_child(&dir, Path::new(&name)) {
                Ok(sub) => (true, reason(&child, &sub)),
                Err(e) => (false, Some(e)),
            }
        };
        entries.push(json!({"name":name,"enter":enter,"reason":note}));
    }
    entries.sort_by(|a, b| a["name"].as_str().cmp(&b["name"].as_str()));
    Ok(json!({"path":path,"writable":writable(&dir),"reason":reason(&path,&dir),"entries":entries}))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn directory_boundaries_and_explicit_creation() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let prefs = Preferences::default();
        let call = |directory: &str, name: Option<&str>| {
            execute(
                &root,
                &prefs,
                Request {
                    disk: None,
                    directory: directory.into(),
                    purpose: Purpose::Join,
                    name: name.map(String::from),
                },
                name.is_some(),
            )
        };
        assert!(call("missing", None).is_err());
        assert!(!root.join("missing").exists());
        for invalid in ["../other", "/tmp", ".hidden", "a/b", "..", ""] {
            assert!(call("", Some(invalid)).is_err());
        }
        call("", Some("照片")).unwrap();
        assert!(call("", Some("照片")).is_err());
        assert!(call("照片", None).unwrap()["reason"].is_null());
        std::os::unix::fs::symlink(root.join("照片"), root.join("link")).unwrap();
        assert!(call("link", Some("bad")).is_err());
        assert!(!root.join("照片/bad").exists());
        fs::create_dir(root.join("照片/.RustSync")).unwrap();
        assert!(call("照片", None).is_err());
        assert_eq!(
            call("", None).unwrap()["entries"].as_array().unwrap().len(),
            1
        );
        assert!(call("../", None).is_err());
        assert!(
            execute(
                &root,
                &prefs,
                Request {
                    disk: Some("/".into()),
                    directory: "".into(),
                    purpose: Purpose::Default,
                    name: None
                },
                false
            )
            .is_err()
        );
    }
}
