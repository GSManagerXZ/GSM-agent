#![cfg(windows)]

use anyhow::{Result, ensure};
use gsm_plugin_sdk::{
    HostFrame, IPC_MAJOR, STREAM_PROTOCOL, TASK_PROTOCOL, WorkerFrame, read_frame, write_frame,
};
use serde_json::{Value, json};
use std::{
    fs,
    path::Path,
    process::{Command, Stdio},
    time::Duration,
};
use tokio::time::timeout;
use uuid::Uuid;

const PLUGIN: &str = env!("CARGO_BIN_EXE_gsm-plugin-terminal-pty");

async fn worker(state: &Path) -> Result<Value> {
    let mut child = tokio::process::Command::new(PLUGIN)
        .arg("worker")
        .env("GSM_NODE_STATE_DIRECTORY", state)
        .env_remove("GSM_TERMINAL_ACTIVATION")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()?;
    let mut input = child.stdin.take().unwrap();
    write_frame(
        &mut input,
        &HostFrame::Hello {
            ipc_major: IPC_MAJOR,
            task_protocol: TASK_PROTOCOL,
            stream_protocol: STREAM_PROTOCOL,
            reload_protocol: 0,
            bridge_protocol: 0,
            task_progress_protocol: 0,
            task_cancel_protocol: 0,
        },
    )
    .await?;
    let frame: Option<WorkerFrame> = read_frame(child.stdout.as_mut().unwrap()).await?;
    ensure!(
        matches!(&frame, Some(WorkerFrame::Ready { plugin_id, version, .. })
        if plugin_id == "terminal.pty" && version == env!("CARGO_PKG_VERSION")),
        "Worker 未就绪：{frame:?}"
    );
    let owner = serde_json::from_slice(&fs::read(state.join("terminal-pty/owner.json"))?)?;
    write_frame(&mut input, &HostFrame::Shutdown).await?;
    drop(input);
    ensure!(child.wait().await?.success(), "测试 Worker 未正常退出");
    Ok(owner)
}

#[tokio::test]
#[ignore = "要求测试环境支持独立 Runner 脱离 Job；仅用临时节点目录"]
async fn concurrent_workers_replace_one_lost_owner_then_reconnect() -> Result<()> {
    let root = tempfile::tempdir()?;
    let state = root.path();
    let directory = state.join("terminal-pty");
    let node = Uuid::new_v4();
    let old = Uuid::new_v4();
    fs::create_dir(&directory)?;
    fs::write(
        state.join("node-identity.json"),
        json!({"nodeId": node}).to_string(),
    )?;
    fs::write(directory.join("runner.lock"), b"")?;
    let mut exited = Command::new(PLUGIN)
        .arg("--version")
        .stdout(Stdio::null())
        .spawn()?;
    ensure!(exited.wait()?.success(), "夹具子进程未正常退出");
    fs::write(
        directory.join("owner.json"),
        json!({
            "protocol": 1, "nodeId": node, "ownerId": old, "state": "running",
            "pid": exited.id(), "startedAtUnixMs": 1,
        })
        .to_string(),
    )?;
    let result = timeout(Duration::from_secs(20), async {
        let (a, b) = tokio::join!(worker(state), worker(state));
        let first = a?;
        ensure!(
            first == b? && first == worker(state).await?,
            "多个 Worker 未接回同一 Runner"
        );
        ensure!(
            first["state"] == "running" && first["ownerId"] != old.to_string(),
            "未建立新身份"
        );
        ensure!(
            state
                .join(format!("terminal-pty-owner-history/{old}.json"))
                .is_file()
                && !directory.join("activate.dev").exists(),
            "缺少旧诊断或仍有未决启动"
        );
        Ok::<_, anyhow::Error>(())
    })
    .await;
    // 所有分支都只通过插件的显式退役入口清理本夹具的空闲 Runner。
    let cleanup = Command::new(PLUGIN)
        .args(["owner", "retire", "--state"])
        .arg(state)
        .status()?;
    ensure!(
        cleanup.success() && !directory.exists(),
        "未能回收临时 Runner：{state:?}"
    );
    result??;
    Ok(())
}
