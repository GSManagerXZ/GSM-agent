use anyhow::{Context, Result};
use std::{fs::File, path::Path, process::Stdio};
use tokio::process::{Child, Command};

// 先把 Worker 自己放进独占作业，子进程出生时即在边界内，避免 spawn 后再分配的崩溃窗口。
#[cfg(windows)]
pub fn guard_worker() -> Result<()> {
    use windows_sys::Win32::{
        Foundation::CloseHandle,
        System::{JobObjects::*, Threading::GetCurrentProcess},
    };
    unsafe {
        let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
        if job.is_null() {
            return Err(std::io::Error::last_os_error().into());
        }
        let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        if SetInformationJobObject(
            job,
            JobObjectExtendedLimitInformation,
            (&limits as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
            std::mem::size_of_val(&limits) as u32,
        ) == 0
            || AssignProcessToJobObject(job, GetCurrentProcess()) == 0
        {
            let error = std::io::Error::last_os_error();
            CloseHandle(job);
            return Err(error).context("无法建立穿透进程回收边界");
        }
        // 唯一不可继承句柄由系统在 Worker 进程退出时关闭，不能在正常 Shutdown 回执前关闭。
    }
    Ok(())
}
#[cfg(target_os = "linux")]
pub fn guard_worker() -> Result<()> {
    Ok(())
}

// frpc 继承租约作为未使用的 stdin。即使旧 Worker 已死，也要等其子进程释放租约。
pub fn lease(path: &Path) -> Result<File> {
    let mut options = File::options();
    options.read(true).write(true).create(true).truncate(false);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.share_mode(0);
    }
    let file = options
        .open(path)
        .context("前任客户端尚未释放租约或状态目录不可用，请稍后核对")?;
    #[cfg(unix)]
    file.try_lock()
        .context("前任客户端尚未释放租约，请稍后核对")?;
    Ok(file)
}

fn command(executable: &Path, dir: &Path) -> Command {
    let mut cmd = Command::new(executable);
    cmd.current_dir(dir)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    #[cfg(windows)]
    cmd.creation_flags(windows_sys::Win32::System::Threading::CREATE_NO_WINDOW);
    #[cfg(target_os = "linux")]
    unsafe {
        // Worker 使用单线程运行时。fork 到 prctl 之间父进程已退出时，不再 exec。
        let parent = libc::getpid();
        cmd.pre_exec(move || {
            if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            if libc::getppid() != parent {
                return Err(std::io::Error::from_raw_os_error(libc::ECHILD));
            }
            Ok(())
        });
    }
    cmd
}
pub fn launch(executable: &Path, dir: &Path, lease: File) -> Result<Child> {
    command(executable, dir)
        .args(["-c", "frpc.toml"])
        .stdin(Stdio::from(lease))
        .spawn()
        .context("启动受管 frpc 失败，请核对执行权限和平台")
}
pub async fn check(executable: &Path, dir: &Path, args: &[&str]) -> Result<Vec<u8>> {
    let child = command(executable, dir)
        .args(args)
        .spawn()
        .context("候选程序无法启动，请核对平台、权限及系统安全软件事件")?;
    let result = tokio::time::timeout(std::time::Duration::from_secs(8), child.wait_with_output())
        .await
        .context("候选程序自检超时")??;
    anyhow::ensure!(
        result.status.success(),
        "候选程序不接受当前配置或参数，退出状态 {}，请保留旧版",
        result.status
    );
    Ok(result.stdout)
}
