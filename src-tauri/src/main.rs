#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

fn main() {
    #[cfg(all(windows, feature = "portable"))]
    {
        let exe = std::env::current_exe().expect("portable executable");
        let data = exe.parent().unwrap().join("Data");
        // SAFETY: Set both portable locations before starting any app threads.
        unsafe {
            std::env::set_var("RUSTSYNC_STATE_DIR", data.join("Desktop"));
            std::env::set_var("WEBVIEW2_USER_DATA_FOLDER", data.join("WebView2"));
        }
    }
    rustsync_app::run();
}
