use std::{
    fs,
    path::{Path, PathBuf},
};

use super::message;

#[cfg(target_os = "android")]
pub(super) mod background;

// Only one child of the private Sync directory can become a share.
// Never expose the sibling device identity, settings or database.
pub(super) fn sync_directory(state: &Path, name: &Path) -> Result<PathBuf, String> {
    if name.file_name() != Some(name.as_os_str())
        || name.as_os_str().eq_ignore_ascii_case(".RustSync")
        || name.to_string_lossy().contains('\\')
    {
        return Err("请填写单个文件夹名称，不要输入路径。".into());
    }
    let root = state.join("Sync");
    let folder = root.join(name);
    for path in [&root, &folder] {
        match fs::create_dir(path) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(message(e)),
        }
        if !fs::symlink_metadata(path).map_err(message)?.is_dir() {
            return Err("同步目录不可用。".into());
        }
    }
    Ok(folder)
}

// Only native picker results on shared storage may be accepted as absolute paths.
fn validate_shared(root: &Path, directory: &Path) -> Result<PathBuf, String> {
    let relative = directory
        .strip_prefix(root)
        .map_err(|_| "请从手机存储中选择文件夹。")?;
    if relative.as_os_str().is_empty()
        || relative
            .components()
            .any(|part| !matches!(part, std::path::Component::Normal(_)))
        || relative
            .iter()
            .next()
            .is_some_and(|name| name.eq_ignore_ascii_case("Android"))
        || relative
            .iter()
            .any(|part| part.eq_ignore_ascii_case(".RustSync"))
        || directory.canonicalize().map_err(message)? != directory
        || !directory.is_dir()
    {
        return Err("不能同步存储根目录、系统目录或无效目录。".into());
    }
    Ok(directory.to_owned())
}

#[cfg(target_os = "android")]
pub(super) mod storage {
    use super::*;
    use serde::Deserialize;
    use std::sync::Mutex;
    use tauri::{
        Manager, Wry,
        plugin::{Builder, PluginHandle, TauriPlugin},
    };

    pub struct Storage {
        plugin: PluginHandle<Wry>,
        selected: Mutex<[Option<PathBuf>; 2]>,
    }

    #[derive(Deserialize)]
    struct Access {
        root: Option<PathBuf>,
    }

    #[derive(Deserialize)]
    struct Selection {
        path: Option<PathBuf>,
    }

    pub fn init() -> TauriPlugin<Wry> {
        Builder::new("shared-storage")
            .setup(|app, api| {
                app.manage(std::sync::Arc::new(Storage {
                    plugin: api.register_android_plugin("org.rustsync.mobile", "StoragePlugin")?,
                    selected: Mutex::default(),
                }));
                Ok(())
            })
            .build()
    }

    impl Storage {
        pub async fn incoming(&self, dismiss: Option<String>) -> Result<serde_json::Value, String> {
            self.plugin
                .run_mobile_plugin_async("incomingFiles", serde_json::json!({"dismiss":dismiss}))
                .await
                .map_err(message)
        }

        pub async fn stage_files(
            &self,
            dir: &Path,
            ticket: Option<String>,
        ) -> Result<Vec<String>, String> {
            #[derive(Deserialize)]
            struct Staged {
                names: Vec<String>,
            }
            let staged: Staged = self
                .plugin
                .run_mobile_plugin_async(
                    "stageFiles",
                    serde_json::json!({"directory":dir,"ticket":ticket}),
                )
                .await
                .map_err(message)?;
            Ok(staged.names)
        }

        pub async fn network_permission(&self, manage: bool) -> Result<serde_json::Value, String> {
            let command = if manage {
                "manageNetwork"
            } else {
                "networkPermission"
            };
            self.plugin
                .run_mobile_plugin_async(command, ())
                .await
                .map_err(message)
        }

        pub async fn scan_invitation(&self) -> Result<serde_json::Value, String> {
            self.plugin
                .run_mobile_plugin_async("scanInvitation", ())
                .await
                .map_err(message)
        }

        pub async fn permission(&self, manage: bool) -> Result<serde_json::Value, String> {
            let command = if manage {
                "manageStorage"
            } else {
                "storagePermission"
            };
            self.plugin
                .run_mobile_plugin_async(command, ())
                .await
                .map_err(message)
        }

        pub async fn schedule_sync(&self, enabled: bool) -> Result<(), String> {
            self.plugin
                .run_mobile_plugin_async::<serde_json::Value>(
                    "scheduleSync",
                    serde_json::json!({ "enabled": enabled }),
                )
                .await
                .map(|_| ())
                .map_err(message)
        }

        pub async fn video_cover(&self, path: &Path) -> Result<Vec<u8>, String> {
            use base64::prelude::*;
            #[derive(Deserialize)]
            struct Cover {
                jpeg: String,
            }
            let cover: Cover = self
                .plugin
                .run_mobile_plugin_async("videoCover", serde_json::json!({ "path": path }))
                .await
                .map_err(message)?;
            BASE64_STANDARD.decode(cover.jpeg).map_err(message)
        }

        pub async fn open_file(&self, path: &Path) -> Result<(), String> {
            self.plugin
                .run_mobile_plugin_async::<()>("openFile", serde_json::json!({ "path": path }))
                .await
                .map_err(message)
        }

        async fn root(&self) -> Result<PathBuf, String> {
            self.plugin
                .run_mobile_plugin_async::<Access>("access", ())
                .await
                .map_err(message)?
                .root
                .ok_or_else(|| "请允许 RustSync 访问所有文件。".into())
        }

        pub async fn choose(&self, receiving: bool) -> Result<Option<PathBuf>, String> {
            let chosen: Selection = self
                .plugin
                .run_mobile_plugin_async("chooseFolder", ())
                .await
                .map_err(message)?;
            let Some(path) = chosen.path else {
                return Ok(None);
            };
            let directory = validate_shared(&self.root().await?, &path)?;
            self.selected.lock().unwrap()[receiving as usize] = Some(directory.clone());
            Ok(Some(directory))
        }

        pub async fn resolve(&self, directory: &Path, receiving: bool) -> Result<PathBuf, String> {
            if self.selected.lock().unwrap()[receiving as usize].as_deref() != Some(directory) {
                return Err("请使用“手机文件夹”按钮选择目录。".into());
            }
            validate_shared(&self.root().await?, directory)
        }

        pub async fn can_restore(&self, state: &Path, directory: &Path) -> bool {
            if directory.parent() == Some(state.join("Sync").as_path()) {
                return directory.is_dir()
                    && directory.canonicalize().is_ok_and(|p| p == directory);
            }
            self.root()
                .await
                .is_ok_and(|root| validate_shared(&root, directory).is_ok())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shared_folders_must_be_real_user_directories() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let photos = root.join("DCIM").join("相册");
        fs::create_dir_all(&photos).unwrap();
        assert_eq!(validate_shared(&root, &photos).unwrap(), photos);
        for path in [
            "",
            "Android/data",
            "android/obb",
            "Documents/.rustsync/cache",
        ] {
            let dir = root.join(path);
            fs::create_dir_all(&dir).unwrap();
            assert!(validate_shared(&root, &dir).is_err());
        }
        // Joining a Windows verbatim path normalizes ".." before validation.
        let traversal = PathBuf::from(format!("{}/DCIM/../DCIM", root.display()));
        assert!(validate_shared(&root, &traversal).is_err());
        assert!(validate_shared(&root, root.parent().unwrap()).is_err());
        fs::write(root.join("file"), b"data").unwrap();
        assert!(validate_shared(&root, &root.join("file")).is_err());
    }

    #[test]
    fn private_shares_are_isolated_from_device_data() {
        let temp = tempfile::tempdir().unwrap();
        let state = temp.path();
        for name in [
            "",
            ".",
            "..",
            "a/b",
            "/tmp",
            "../identity.key",
            "a\\b",
            ".RustSync",
        ] {
            assert!(sync_directory(state, Path::new(name)).is_err(), "{name}");
        }
        let photos = sync_directory(state, Path::new("手机相册")).unwrap();
        assert_eq!(photos, state.join("Sync").join("手机相册"));
        assert!(photos.is_dir());
        assert_eq!(
            sync_directory(state, Path::new("手机相册")).unwrap(),
            photos
        );
    }
}
