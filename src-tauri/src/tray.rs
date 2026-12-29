use tauri::{
    AppHandle, Manager, Window, WindowEvent,
    menu::MenuBuilder,
    tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent},
};

const TRAY: &str = "rustsync";
const MAIN: &str = "main";

pub fn restore(app: &AppHandle) {
    if let Some(window) = app.get_webview_window(MAIN)
        && let Err(error) = window
            .show()
            .and_then(|_| window.unminimize())
            .and_then(|_| window.set_focus())
    {
        eprintln!("无法恢复 RustSync 窗口：{error}");
    }
}

pub fn install(app: &AppHandle) -> Result<(), Box<dyn std::error::Error>> {
    let menu = MenuBuilder::new(app)
        .text("rustsync.restore", "显示主窗口")
        .separator()
        .text("rustsync.exit", "彻底退出")
        .build()?;
    let icon = app.default_window_icon().ok_or("缺少应用图标")?;
    TrayIconBuilder::with_id(TRAY)
        .icon(icon.clone())
        .tooltip("RustSync · 单击显示主窗口，右键打开菜单")
        .menu(&menu)
        .show_menu_on_left_click(false)
        .on_menu_event(|app, event| match event.id().as_ref() {
            "rustsync.restore" => restore(app),
            "rustsync.exit" => app.exit(0),
            _ => {}
        })
        .on_tray_icon_event(|tray, event| {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = event
            {
                restore(tray.app_handle());
            }
        })
        .build(app)?;
    Ok(())
}

pub fn on_window_event(window: &Window, event: &WindowEvent) {
    // 托盘不可用时保留原退出路径，避免留下无法恢复的后台进程。
    if let WindowEvent::CloseRequested { api, .. } = event
        && window.label() == MAIN
        && window.app_handle().tray_by_id(TRAY).is_some()
        && window.hide().is_ok()
    {
        api.prevent_close();
    }
}
