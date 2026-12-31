//! Windows integration test for the packaged reader, using a separate WebView2 profile.
use super::*;
use rustsync::plugins::Request;
use serde_json::json;
use std::{thread, time::Duration};

fn evaluate(window: &WebviewWindow, script: &str) -> serde_json::Value {
    let (tx, rx) = std::sync::mpsc::channel();
    window
        .eval_with_callback(script.to_owned(), move |value| {
            let _ = tx.send(value);
        })
        .unwrap();
    let value = rx.recv_timeout(Duration::from_secs(5)).unwrap();
    serde_json::from_str(&value).unwrap()
}

fn wait_until(mut predicate: impl FnMut() -> bool) {
    for _ in 0..100 {
        if predicate() {
            return;
        }
        thread::sleep(Duration::from_millis(100));
    }
    panic!("reader did not reach expected state");
}

fn check_scroll(app: &tauri::AppHandle, id: &str, hash: &str) {
    let open = |path: &str| {
        let data = json!({
            "repo":{"backendId":id}, "mode":"book", "title":path, "storageKey":path,
            "book":{"key":json!(["小说",path]).to_string(),"kind":"小说","root":"","path":path,
                "pages":[{"file":{"path":path,"name":path,"ext":"txt","contentHash":hash}}]}
        })
        .to_string();
        let target = serde_json::from_str(&data).unwrap();
        assert!(
            async_runtime::block_on(open_reading_window(
                app.clone(),
                "reader-book-test".into(),
                path.into(),
                data,
            ))
            .unwrap()
        );
        let label = app
            .state::<ReaderContexts>()
            .active_label(&target)
            .unwrap()
            .unwrap();
        let window = app.get_webview_window(&label).unwrap();
        window.hide().unwrap();
        wait_until(|| evaluate(&window, "!!document.querySelector('.reader-stage p')") == true);
        window
    };
    // Read the persisted value from a second window after the first is gone.
    let observer = open("observer.txt");
    let saved = || {
        evaluate(&observer, "JSON.parse(localStorage.getItem('book.txt'))?.y")
            .as_f64()
            .unwrap_or(-1.0)
    };
    for close in [
        "window.__TAURI__.window.getCurrentWindow().close()",
        "document.querySelector('nav button').click()",
    ] {
        let window = open("book.txt");
        let scroll = |y: u32, action: &str| {
            window.eval(format!("(()=>{{const stage=document.querySelector('.reader-stage');stage.scrollTop={y};stage.onscroll();{action}}})()")).unwrap();
        };
        assert_eq!(
            evaluate(
                &window,
                "document.querySelector('.reader-stage').scrollHeight > innerHeight && document.body.scrollHeight <= innerHeight + 1"
            ),
            true
        );
        scroll(347, "");
        wait_until(|| (saved() - 347.0).abs() < 1.0);
        // Trigger close in the same task as the scroll, before IPC completes.
        scroll(625, close);
        wait_until(|| app.get_webview_window(window.label()).is_none());
        let y = saved();
        assert!((y - 625.0).abs() < 1.0, "{close} saved {y}");
    }
    close_repo(app, id);
}

#[test]
#[ignore = "opens isolated native Windows WebView2 windows"]
fn native_reader_saves_scroll_before_close() {
    const CHILD: &str = "RUSTSYNC_READER_WEBVIEW_TEST";
    if std::env::var_os(CHILD).is_none() {
        // The runtime picks up its data directory at process startup.
        let temp = tempfile::tempdir().unwrap();
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .env(CHILD, "1")
            .env("WEBVIEW2_USER_DATA_FOLDER", temp.path().join("webview"))
            .env("RUSTSYNC_STATE_DIR", temp.path().join("state"))
            .args([
                "--ignored",
                "native_reader_saves_scroll_before_close",
                "--nocapture",
            ])
            .status()
            .unwrap();
        assert!(status.success());
        return;
    }
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap().join("work");
    fs::create_dir(&root).unwrap();
    for path in ["book.txt", "observer.txt"] {
        fs::write(root.join(path), "original text line\n".repeat(180)).unwrap();
    }
    let state = temp.path().join("device");
    let device = Receiver::open_device(&state).unwrap();
    let desktop = Desktop {
        settings_path: state.join("desktop.json"),
        preferences: Default::default(),
        listener: Default::default(),
        repositories: Default::default(),
        folder_changes: Default::default(),
        startup: tokio::sync::watch::channel(Some(Vec::new())).0,
    };
    let (id, hash) = async_runtime::block_on(async {
        let folder = FolderReplica::open(&device, &root).unwrap();
        folder.initialize_files().unwrap();
        let pairing = folder.create_repository().await.unwrap();
        let id = Receiver::repository_id(&pairing).unwrap();
        let hash = folder.indexed_hash("book.txt").unwrap();
        desktop
            .register_folder(id.clone(), folder, pairing)
            .await
            .unwrap();
        desktop
            .preferences
            .lock()
            .unwrap()
            .plugins
            .apply(
                Request::Set {
                    plugin: "org.rustsync.library".into(),
                    repo: None,
                    enabled: Some(true),
                    values: None,
                },
                &[],
            )
            .unwrap();
        (id, hash)
    });
    let mut context = crate::app_context();
    context.config_mut().app.windows.clear();
    let app = tauri::Builder::default()
        .any_thread()
        .manage(desktop)
        .manage(ReaderContexts::default())
        .invoke_handler(crate::handle_invoke)
        .build(context)
        .unwrap();
    let handle = app.handle().clone();
    let runner = thread::spawn(move || {
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            check_scroll(&handle, &id, &hash)
        }));
        handle.exit(0);
        result
    });
    app.run_return(|_, event| {
        if let tauri::RunEvent::ExitRequested {
            code: None, api, ..
        } = event
        {
            api.prevent_exit();
        }
    });
    if let Err(err) = runner.join().unwrap() {
        std::panic::resume_unwind(err)
    }
}
