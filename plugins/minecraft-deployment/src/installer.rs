use crate::model::error;
use gsm_plugin_sdk::{CallCode, CallError, TaskContext};
use std::{path::Path, process::Stdio, time::Duration};

pub(crate) struct Outcome {
    pub(crate) exit: i32,
}

/// 以固定参数数组执行安装器，输出写入插件私有日志；超时或被取消时终止该子进程。
pub(crate) async fn run(
    program: &Path,
    java: Option<&gsm_java_home::Java>,
    args: &[String],
    cwd: &Path,
    limit: Duration,
    log: &Path,
    context: &TaskContext,
) -> Result<Outcome, CallError> {
    if context.is_cancellation_requested() {
        return Err(context.complete_cancelled());
    }
    run_with_signal(program, java, args, cwd, limit, log, context.cancelled())
        .await?
        .ok_or_else(|| context.complete_cancelled())
}

pub(crate) async fn run_with_signal(
    program: &Path,
    java: Option<&gsm_java_home::Java>,
    args: &[String],
    cwd: &Path,
    limit: Duration,
    log: &Path,
    cancellation: impl std::future::Future<Output = ()>,
) -> Result<Option<Outcome>, CallError> {
    std::fs::create_dir_all(cwd).map_err(|cause| {
        error(
            CallCode::Unavailable,
            format!("创建安装器工作目录 {} 失败：{cause}", cwd.display()),
        )
    })?;
    if let Some(parent) = log.parent() {
        std::fs::create_dir_all(parent).map_err(|cause| {
            error(
                CallCode::Unavailable,
                format!("创建安装日志目录 {} 失败：{cause}", parent.display()),
            )
        })?;
    }
    // 写入时间戳分隔标记，便于多次重试时定位最新日志
    let timestamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let separator = format!(
        "\n========== 安装开始 {} ({}) ==========\n",
        timestamp,
        chrono::DateTime::from_timestamp(timestamp as i64, 0)
            .map(|dt| dt.format("%Y-%m-%d %H:%M:%S UTC").to_string())
            .unwrap_or_default()
    );
    let file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(log)
        .map_err(|cause| {
            error(
                CallCode::Unavailable,
                format!("打开安装日志 {} 失败：{cause}", log.display()),
            )
        })?;
    use std::io::Write;
    let _ = writeln!(&file, "{}", separator);
    let stdout = Stdio::from(file.try_clone().map_err(|cause| {
        error(
            CallCode::Unavailable,
            format!("复制安装日志句柄失败：{cause}"),
        )
    })?);
    let stderr = Stdio::from(file);
    let mut command = tokio::process::Command::new(program);
    command
        .args(args)
        .current_dir(cwd)
        .kill_on_drop(true)
        .stdin(Stdio::null())
        .stdout(stdout)
        .stderr(stderr);
    if let Some(java) = java {
        command.envs(java.overrides());
    }
    #[cfg(target_os = "linux")]
    if java.is_some() {
        // 受管安装器不应在 Worker 被强制中止、文件锁释放后继续运行。
        let owner = std::process::id() as libc::pid_t;
        unsafe {
            command.pre_exec(move || {
                if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                if libc::getppid() != owner {
                    return Err(std::io::Error::other("安装器的 Worker 已退出"));
                }
                Ok(())
            });
        }
    }
    #[cfg(windows)]
    {
        command.creation_flags(0x08000000);
    }
    let mut child = command.spawn().map_err(|cause| {
        error(
            CallCode::Unavailable,
            format!(
                "无法启动安装器（{}）：{cause}；日志：{}",
                program.display(),
                log.display()
            ),
        )
    })?;
    let cancelled = tokio::select! {
        result = tokio::time::timeout(limit, child.wait()) => match result {
            Ok(Ok(status)) => return Ok(Some(Outcome { exit: status.code().unwrap_or(-1) })),
            Ok(Err(cause)) => return Err(error(CallCode::OutcomeUnknown, format!("未确认安装器退出：{cause}；请核对原任务"))),
            Err(_) => false,
        },
        _ = cancellation => true,
    };
    child.kill().await.map_err(|_| {
        error(
            CallCode::OutcomeUnknown,
            "未确认原安装器已停止；请核对原任务，不要重发",
        )
    })?;
    if cancelled {
        return Ok(None);
    }
    Err(error(
        CallCode::Unavailable,
        format!(
            "安装器运行超过 {} 分钟已被终止；日志：{}",
            limit.as_secs() / 60,
            log.display()
        ),
    ))
}
