use crate::model::error;
use gsm_plugin_sdk::{CallCode, CallError, TaskContext};
use std::{path::Path, process::Stdio, time::Duration};

pub(crate) struct Outcome {
    pub(crate) exit: i32,
}

/// 以固定参数数组执行安装器，输出写入插件私有日志；超时或被取消时终止该子进程。
pub(crate) async fn run(
    program: &Path,
    args: &[String],
    cwd: &Path,
    limit: Duration,
    log: &Path,
    context: &TaskContext,
) -> Result<Outcome, CallError> {
    if context.is_cancellation_requested() {
        return Err(context.complete_cancelled());
    }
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
        .stdin(Stdio::null())
        .stdout(stdout)
        .stderr(stderr);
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
    let status = match tokio::time::timeout(limit, child.wait()).await {
        Ok(result) => result.map_err(|cause| {
            error(
                CallCode::Unavailable,
                format!("等待安装器退出失败：{cause}"),
            )
        })?,
        Err(_) => {
            let _ = child.kill().await;
            let _ = child.wait().await;
            return Err(error(
                CallCode::Unavailable,
                format!(
                    "安装器运行超过 {} 分钟已被终止；日志：{}",
                    limit.as_secs() / 60,
                    log.display()
                ),
            ));
        }
    };
    Ok(Outcome {
        exit: status.code().unwrap_or(-1),
    })
}
