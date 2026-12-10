#![cfg(target_os = "linux")]

use serde_json::Value;
use std::{
    fs,
    os::unix::net::UnixStream,
    path::Path,
    process::{Child, Command},
    thread::sleep,
    time::{Duration, Instant},
};
use uuid::Uuid;

struct Runner(Child);

impl Drop for Runner {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn record(state: &Path) -> Option<Value> {
    let bytes = fs::read(state.join("terminal-pty/owner.json")).ok()?;
    Some(serde_json::from_slice(&bytes).unwrap())
}

fn start(state: &Path, node: Uuid) -> (Runner, Value) {
    let mut runner = Runner(
        Command::new(env!("CARGO_BIN_EXE_gsm-plugin-terminal-pty"))
            .arg("runner")
            .arg("--state")
            .arg(state)
            .arg("--node-id")
            .arg(node.to_string())
            .spawn()
            .unwrap(),
    );
    let deadline = Instant::now() + Duration::from_secs(5);
    let endpoint = state.join("terminal-pty/runner.sock");
    loop {
        assert!(
            runner.0.try_wait().unwrap().is_none(),
            "测试 Runner 提前退出"
        );
        if let Some(owner) = record(state)
            && owner["pid"].as_u64() == Some(u64::from(runner.0.id()))
            && owner["state"] == "running"
            && UnixStream::connect(&endpoint).is_ok()
        {
            return (runner, owner);
        }
        assert!(Instant::now() < deadline, "等待测试 Runner 就绪超时");
        sleep(Duration::from_millis(20));
    }
}

fn terminate(mut runner: Runner, state: &Path, running: &Value) {
    // 只向本测试创建且尚未回收的子 PID 发信号。
    assert!(runner.0.try_wait().unwrap().is_none());
    let pid = i32::try_from(runner.0.id()).unwrap();
    assert_eq!(unsafe { libc::kill(pid, libc::SIGTERM) }, 0);
    let deadline = Instant::now() + Duration::from_secs(5);
    let status = loop {
        if let Some(status) = runner.0.try_wait().unwrap() {
            break status;
        }
        assert!(
            Instant::now() < deadline,
            "等待测试 Runner 处理 SIGTERM 超时"
        );
        sleep(Duration::from_millis(20));
    };
    assert!(status.success(), "测试 Runner 未正常退出：{status}");
    let stopped = record(state).unwrap();
    assert_eq!(stopped["state"], "stopped");
    assert_eq!(stopped["ownerId"], running["ownerId"]);
    assert_eq!(stopped["boot"], running["boot"]);
    assert!(!state.join("terminal-pty/runner.sock").exists());
}

#[test]
fn sigterm_releases_socket_and_allows_same_boot_restart() {
    let dir = tempfile::tempdir().unwrap();
    let node = Uuid::new_v4();
    let (first, first_owner) = start(dir.path(), node);
    terminate(first, dir.path(), &first_owner);
    let (second, second_owner) = start(dir.path(), node);
    assert_ne!(second_owner["ownerId"], first_owner["ownerId"]);
    assert_eq!(second_owner["boot"], first_owner["boot"]);
    terminate(second, dir.path(), &second_owner);
}
