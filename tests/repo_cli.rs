use std::{
    fs,
    io::{BufRead, BufReader, Write},
    path::Path,
    process::{Child, Command, Stdio},
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

struct PeerProcess(Child);
impl Drop for PeerProcess {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn start(root: &Path, name: &str, invitation: Option<&str>) -> (PeerProcess, String) {
    let mut command = Command::new(env!("CARGO_BIN_EXE_rustsync"));
    command
        .current_dir(root)
        .args([
            "--state",
            &format!("{name}-device"),
            "repo",
            name,
            "--bind",
            "127.0.0.1:0",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped());
    if invitation.is_some() {
        command.arg("--join");
    }
    let mut peer = PeerProcess(command.spawn().unwrap());
    if let Some(code) = invitation {
        writeln!(peer.0.stdin.take().unwrap(), "{code}").unwrap();
    }
    let stdout = peer.0.stdout.take().unwrap();
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let _ = tx.send(BufReader::new(stdout).lines().next());
    });
    let code = rx
        .recv_timeout(Duration::from_secs(30))
        .unwrap()
        .expect("no invitation")
        .unwrap();
    assert!(code.starts_with("RS4-"));
    (peer, code)
}

fn wait_for(path: &Path, expected: &[u8]) {
    let deadline = Instant::now() + Duration::from_secs(45);
    while fs::read(path).as_deref().ok() != Some(expected) {
        assert!(
            Instant::now() < deadline,
            "sync timed out at {}",
            path.display()
        );
        thread::sleep(Duration::from_millis(100));
    }
}

#[test]
fn one_shot_commands_use_the_selected_repository_and_check_last_copy() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    for name in ["a", "b"] {
        fs::create_dir(root.join(name)).unwrap();
    }
    fs::write(root.join("a/doc"), b"example").unwrap();
    let (a, code) = start(root, "a", None);
    let cli = |args: &[&str], invite: Option<&str>| {
        let mut child = Command::new(env!("CARGO_BIN_EXE_rustsync"))
            .current_dir(root)
            .args(["--state", "b-device"])
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        if let Some(value) = invite {
            writeln!(child.stdin.take().unwrap(), "{value}").unwrap();
        }
        child.wait_with_output().unwrap()
    };
    let run = |args: &[&str], invite: Option<&str>| {
        let result = cli(args, invite);
        assert!(
            result.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&result.stderr)
        );
        String::from_utf8(result.stdout).unwrap()
    };
    run(&["sync", "b", "--join", "--index-only"], Some(&code));
    assert!(!root.join("b/doc").exists());
    assert!(run(&["list", "b"], None).contains("not-downloaded\t7\tdoc"));
    run(&["get", "b", "doc"], None);
    assert_eq!(fs::read(root.join("b/doc")).unwrap(), b"example");
    let denied = cli(&["release", "b", "doc"], None);
    assert!(!denied.status.success());
    assert_eq!(fs::read(root.join("b/doc")).unwrap(), b"example");
    run(&["sync", "b", "--selective", "--index-only"], None);
    run(&["release", "b", "doc"], None);
    assert!(!root.join("b/doc").exists());
    run(&["get", "b", "doc"], None);
    drop(a);
    assert!(run(&["list", "b"], None).contains("local\t7\tdoc"));
    assert!(!cli(&["release", "b", "doc"], None).status.success());
    assert_eq!(fs::read(root.join("b/doc")).unwrap(), b"example");
}

#[test]
fn cli_member_can_invite_and_sync_after_first_process_exits() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    for name in ["a", "b", "c"] {
        fs::create_dir(root.join(name)).unwrap();
    }
    fs::write(root.join("a/sample"), b"first").unwrap();
    let (a, ab) = start(root, "a", None);
    let (_b, bc) = start(root, "b", Some(&ab));
    wait_for(&root.join("b/sample"), b"first");
    drop(a);
    let (_c, _) = start(root, "c", Some(&bc));
    wait_for(&root.join("c/sample"), b"first");
    fs::write(root.join("c/sample"), b"edited on c").unwrap();
    wait_for(&root.join("b/sample"), b"edited on c");
}
