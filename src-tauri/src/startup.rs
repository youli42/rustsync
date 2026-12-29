use std::hash::{DefaultHasher, Hash, Hasher};

use windows::Win32::{
    Foundation::{CloseHandle, ERROR_ALREADY_EXISTS, GetLastError},
    System::Threading::{CreateEventW, INFINITE, SetEvent, WaitForSingleObject},
};
use windows_registry::CURRENT_USER;

const RUN: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
const NAME: &str = "RustSync";

pub fn login(enabled: Option<bool>) -> Result<bool, String> {
    if !cfg!(feature = "portable") && std::env::var_os("RUSTSYNC_STATE_DIR").is_some() {
        return Err("隔离实例不使用系统登录项".into());
    }
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let command = format!("\"{}\" --background", exe.to_str().ok_or("程序路径无效")?);
    if command.encode_utf16().count() > 260 && enabled == Some(true) {
        return Err("登录命令超过 260 字符".into());
    }
    update(RUN, &command, enabled, None)
}

fn update(
    path: &str,
    command: &str,
    enabled: Option<bool>,
    transaction: Option<&windows_registry::Transaction>,
) -> Result<bool, String> {
    let apply = || -> windows_registry::Result<bool> {
        let mut options = CURRENT_USER.options();
        options.read();
        if let Some(tx) = transaction {
            options.transaction(tx);
        }
        if enabled.is_some() {
            options.write();
        }
        if enabled == Some(true) {
            options.create();
        }
        let key = match options.open(path) {
            Ok(key) => key,
            Err(e) if e.code().0 as u32 == 0x80070002 => return Ok(false),
            Err(e) => return Err(e),
        };
        let old = match key.get_string(NAME) {
            Ok(s) => Some(s),
            Err(e) if e.code().0 as u32 == 0x80070002 => None,
            Err(e) => return Err(e),
        };
        if old.as_deref().is_some_and(|value| value != command) {
            return Err(std::io::Error::from_raw_os_error(183).into());
        }
        if let Some(on) = enabled {
            if on {
                key.set_string(NAME, command)?;
            } else if old.as_deref() == Some(command) {
                key.remove_value(NAME)?;
            }
            return Ok(on);
        }
        Ok(old.as_deref() == Some(command))
    };
    apply().map_err(|e| {
        if e.code().0 as u32 == 0x800700b7 {
            "已有其他 RustSync 登录项，请先核对程序位置".to_owned()
        } else {
            e.to_string()
        }
    })
}

// A session-local auto-reset event also queues a manual launch during setup.
pub fn start(
    mut context: tauri::Context<tauri::Wry>,
) -> Option<(tauri::Context<tauri::Wry>, usize)> {
    let mut hash = DefaultHasher::new();
    std::env::var_os("RUSTSYNC_STATE_DIR").hash(&mut hash);
    let name = windows::core::HSTRING::from(format!("Local\\RustSync-{}", hash.finish()));
    let silent = std::env::args_os().any(|a| a == "--background");
    let handle = claim(&name, silent)?;
    if silent {
        for window in &mut context.config_mut().app.windows {
            if window.label == "main" {
                window.visible = false;
            }
        }
    }
    Some((context, handle))
}

fn claim(name: &windows::core::HSTRING, silent: bool) -> Option<usize> {
    // SAFETY: name lives through creation. Only the waiting thread owns the primary handle.
    unsafe {
        let event = CreateEventW(None, false, false, name).expect("创建实例事件失败");
        if GetLastError() == ERROR_ALREADY_EXISTS {
            if !silent {
                let _ = SetEvent(event);
            }
            let _ = CloseHandle(event);
            return None;
        }
        Some(event.0 as usize)
    }
}
pub fn listen(app: tauri::AppHandle, event: usize) {
    std::thread::spawn(move || {
        // SAFETY: the primary event remains open for the process lifetime.
        let handle = windows::Win32::Foundation::HANDLE(event as _);
        while unsafe { WaitForSingleObject(handle, INFINITE) }.0 == 0 {
            super::tray::restore(&app);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn login_transaction() {
        let path = format!(
            r"Software\RustSync-Test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        let tx = windows_registry::Transaction::new().unwrap();
        let toggle = |value| {
            update(
                &path,
                r#""D:\Space 路径\RustSync.exe" --background"#,
                value,
                Some(&tx),
            )
            .unwrap()
        };
        assert!(!toggle(None));
        assert!(toggle(Some(true)));
        assert!(toggle(None));
        assert!(update(&path, "different", Some(false), Some(&tx)).is_err());
        assert!(toggle(None));
        assert!(!toggle(Some(false)));
        assert!(!toggle(None));
        drop(tx);
        assert!(CURRENT_USER.open(path).is_err());
    }

    #[test]
    fn duplicate_launch() {
        let name =
            windows::core::HSTRING::from(format!("Local\\RustSync-Test-{}", std::process::id()));
        let handle = windows::Win32::Foundation::HANDLE(claim(&name, true).unwrap() as _);
        // SAFETY: this test owns the primary handle until CloseHandle.
        unsafe {
            assert!(claim(&name, true).is_none());
            assert_eq!(WaitForSingleObject(handle, 0).0, 258);
            assert!(claim(&name, false).is_none());
            assert_eq!(WaitForSingleObject(handle, 0).0, 0);
            CloseHandle(handle).unwrap();
        }
    }
}
