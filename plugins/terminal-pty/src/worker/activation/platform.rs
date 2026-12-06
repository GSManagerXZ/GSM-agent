#[cfg(unix)]
use anyhow::Context;
use anyhow::{Result, bail};
#[cfg(unix)]
use std::{
    path::Path,
    process::{Command, Stdio},
};
#[cfg(windows)]
mod windows;
#[cfg(unix)]
use uuid::Uuid;
#[cfg(windows)]
pub(super) use windows::spawn;

pub(super) fn use_systemd() -> Result<bool> {
    match std::env::var("GSM_TERMINAL_ACTIVATION") {
        Err(std::env::VarError::NotPresent) => Ok(false),
        Ok(mode) if mode == "systemd" && cfg!(target_os = "linux") => Ok(true),
        _ => bail!("宿主提供了不受支持的 PTY Runner 激活方式"),
    }
}

#[cfg(unix)]
pub(super) fn spawn(binary: &Path, state: &Path, node_id: Uuid) -> Result<()> {
    let mut command = Command::new(binary);
    command
        .arg("runner")
        .arg("--state")
        .arg(state)
        .arg("--node-id")
        .arg(node_id.to_string())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    use std::os::unix::process::CommandExt;
    // 仅开发直起使用；正式 Linux 必须由独立 systemd unit 激活，setsid 不能脱离 cgroup。
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = command
        .spawn()
        .context("无法独立启动 PTY Runner；不会回退为继承宿主生命周期的进程")?;
    // 开发模式的子进程可能先于 Worker 退出；独立等待线程只回收句柄，不持有 Worker IPC，也不会停止 Runner。
    let _ = std::thread::Builder::new()
        .name("pty-runner-reap".into())
        .spawn(move || {
            let _ = child.wait();
        });
    Ok(())
}
