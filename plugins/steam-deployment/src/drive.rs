#[cfg(target_os = "linux")]
use crate::linux::Run;
#[cfg(windows)]
use crate::windows::Run;
use crate::{
    auth_output::LoginOutput,
    challenge::{Kind, Secret, Session},
    steamcmd::{Output, Rejection, sample},
};
use gsm_plugin_sdk::{CallCode, CallError, TaskContext, TaskProgress};
use std::{num::NonZeroU32, time::Duration};
use tokio::{sync::oneshot, time::timeout};

const CLEANUP_LIMIT: Duration = Duration::from_secs(20);

// 执行时长由 SteamCMD 决定，只有明确取消、挑战和清理有各自的边界。
async fn until_cancelled<T>(
    work: impl Future<Output = T>,
    cancel: impl Future<Output = ()>,
) -> Option<T> {
    tokio::select! {
        result = work => Some(result),
        _ = cancel => None,
    }
}

pub(crate) async fn phase(context: &TaskContext, name: &str) {
    report(context, sample(name)).await;
}

async fn report_change(
    context: &TaskContext,
    previous: &mut Option<TaskProgress>,
    progress: Option<TaskProgress>,
) {
    if let Some(progress) = progress
        && previous.as_ref() != Some(&progress)
    {
        *previous = Some(progress.clone());
        report(context, progress).await;
    }
}

fn rejected(reason: Rejection, cached: bool) -> CallError {
    error(
        CallCode::Unavailable,
        match reason {
            Rejection::Connection => {
                "[STEAM_CONNECTION_FAILED] SteamCMD 无法连接 Steam；请检查节点网络后重试"
            }
            Rejection::Expired => {
                "[STEAM_CHALLENGE_EXPIRED] 此次 Steam 认证挑战已过期；请重新认证，不要重发原输入"
            }
            Rejection::Unsupported => {
                "[STEAM_PROMPT_UNSUPPORTED] 无法安全识别 SteamCMD 当前提示；已停止应答，请检查工具版本后重新认证"
            }
            Rejection::Authentication if cached => {
                "[STEAM_AUTH_REQUIRED] SteamCMD 无法使用缓存免交互登录；请重新认证此账号"
            }
            Rejection::Authentication => {
                "[STEAM_AUTH_REJECTED] SteamCMD 未接受本次认证；请重新认证，不要重发原输入"
            }
            _ => {
                "[STEAM_AUTH_PROCESS_FAILED] SteamCMD 认证阶段报告非认证错误；请查询原任务与节点状态"
            }
        },
    )
}

fn authentication_result(
    output: &mut LoginOutput,
    exit: i32,
    pending: bool,
    cached: bool,
) -> Result<(), CallError> {
    if output.authenticated(exit) && !pending {
        return Ok(());
    }
    if let Some(reason) = output.failure {
        return Err(rejected(reason, cached));
    }
    if exit == 0 {
        return Err(error(
            CallCode::OutcomeUnknown,
            "SteamCMD 正常退出但未提供可核实的登录终态；请查询原任务，不要重放认证",
        ));
    }
    Err(error(
        CallCode::Unavailable,
        format!(
            "[STEAM_AUTH_PROCESS_FAILED] SteamCMD 认证进程以退出码 {exit} 结束，日志未证实具体拒绝原因；请检查工具与节点后重新认证"
        ),
    ))
}

pub(crate) fn error(code: CallCode, message: impl Into<String>) -> CallError {
    CallError {
        code,
        message: message.into(),
    }
}

async fn stop(run: &mut Run, prior: CallError) -> CallError {
    match timeout(CLEANUP_LIMIT, run.stop()).await {
        Ok(Ok(())) => prior,
        _ => error(
            CallCode::OutcomeUnknown,
            "不能确认 SteamCMD 原进程已停止；请查询原任务，不要重新提交",
        ),
    }
}

pub(crate) async fn preflight(run: &mut Run, context: &TaskContext) -> Result<(), CallError> {
    let mut output = Output::probe();
    let probe = async {
        let mut previous = None;
        while let Some(bytes) = run.read().await? {
            report_change(context, &mut previous, output.read(&bytes)).await;
        }
        run.wait().await
    };
    match until_cancelled(probe, context.cancelled()).await {
        None => Err(stop(run, context.complete_cancelled()).await),
        Some(Ok(exit)) => match output.finish(exit == 0) {
            Ok(true) => Ok(()),
            Err(Rejection::Connection) => Err(rejected(Rejection::Connection, false)),
            _ => Err(error(
                CallCode::Unavailable,
                format!(
                    "[STEAM_PROBE_FAILED] SteamCMD 检测未确认 Steam API 正常加载、卸载和退出（退出码 {exit}）；请检查工具和节点联网后重试"
                ),
            )),
        },
        Some(Err(_)) => Err(stop(
            run,
            error(
                CallCode::OutcomeUnknown,
                "SteamCMD 启动检测回执中断；请核对原任务",
            ),
        )
        .await),
    }
}

pub(crate) async fn authenticate(
    run: &mut Run,
    session: Option<&Session>,
    context: &TaskContext,
) -> Result<(), CallError> {
    let authentication = async {
        let mut output = LoginOutput::default();
        let mut pending: Option<oneshot::Receiver<Secret>> = None;
        let mut previous = None;
        let mut progress = None;
        let mut approval = false;
        loop {
            let deadline = session.and_then(Session::deadline);
            tokio::select! {
                _ = async { if let Some(at) = deadline { tokio::time::sleep_until(at).await; } }, if deadline.is_some() => {
                    return Err(rejected(Rejection::Expired, false));
                }
                result = run.read() => {
                    let chunk = match result {
                        Ok(Some(chunk)) => chunk,
                        Ok(None) => break,
                        Err(_) => return Err(error(CallCode::OutcomeUnknown, "SteamCMD 认证输出断开；不能确认原登录结果")),
                    };
                    let prompt = output.read(&chunk);
                    if let Some(reason) = output.failure {
                        return Err(rejected(reason, session.is_none()));
                    }
                    if output.logged_in() && approval {
                        if let Some(session) = session { session.clear_prompt(); }
                        approval = false;
                    }
                    if let Some(kind) = prompt {
                        let Some(session) = session else {
                            return Err(rejected(Rejection::Authentication, true));
                        };
                        if matches!(kind, Kind::Password) && previous.is_some() {
                            return Err(rejected(Rejection::Authentication, false));
                        }
                        if pending.is_some() {
                            return Err(rejected(Rejection::Unsupported, false));
                        }
                        if approval && kind == Kind::DeviceApproval { continue; }
                        session.clear_prompt();
                        pending = session.prompt(kind).map_err(|_| error(CallCode::Unavailable, "SteamCMD 认证挑战状态已改变"))?;
                        previous = Some(kind);
                        approval = kind == Kind::DeviceApproval;
                        report_change(context, &mut progress, Some(sample(if approval { "waitingForApproval" } else { "waitingForInput" }))).await;
                    } else if pending.is_none() && !approval && let Some(stage) = output.phase {
                        let stage = match stage {
                            "connecting" if session.is_some() => "authenticating",
                            "connecting" => "verifyingCache",
                            _ => stage,
                        };
                        report_change(context, &mut progress, Some(sample(stage))).await;
                    }
                }
                reply = next_secret(&mut pending), if pending.is_some() => {
                    pending = None;
                    let secret = reply.map_err(|_| rejected(Rejection::Expired, false))?;
                    run.write_secret(secret).await.map_err(|_| error(CallCode::OutcomeUnknown, "SteamCMD 输入写入失败或结果未知；不能重发凭据"))?;
                    report_change(context, &mut progress, Some(sample("authenticating"))).await;
                }
            }
        }
        let exit = run.wait().await.map_err(|_| {
            error(
                CallCode::OutcomeUnknown,
                "未收到原 SteamCMD 认证进程退出回执",
            )
        })?;
        authentication_result(&mut output, exit, pending.is_some(), session.is_none())
    };
    let result = until_cancelled(authentication, context.cancelled()).await;
    if let Some(session) = session {
        session.clear_prompt();
    }
    match result {
        Some(Ok(())) => Ok(()),
        Some(Err(failure)) => Err(stop(run, failure).await),
        None => Err(stop(run, context.complete_cancelled()).await),
    }
}

async fn next_secret(
    pending: &mut Option<oneshot::Receiver<Secret>>,
) -> Result<Secret, oneshot::error::RecvError> {
    match pending.as_mut() {
        Some(ready) => ready.await,
        None => std::future::pending().await,
    }
}

fn download_progress(
    output: &mut Output,
    login: &mut LoginOutput,
    bytes: &[u8],
) -> Result<Option<TaskProgress>, CallError> {
    let connected = login.logged_in();
    if !connected && login.read(bytes).is_some() {
        return Err(rejected(Rejection::Authentication, true));
    }
    let progress = output.read(bytes);
    if !output.verification_pass {
        return Ok(progress);
    }
    if !login.logged_in() {
        return Ok(None);
    }
    // 只在确认登录的这一刻补等待提示，之后的静默和未知输出不覆盖实际进度。
    Ok(progress.or_else(|| (!connected).then(|| sample("waitingForVerification"))))
}

pub(crate) async fn download(
    run: &mut Run,
    app_id: NonZeroU32,
    context: &TaskContext,
    verification_pass: bool,
) -> Result<(), CallError> {
    let work = async {
        let mut previous = None;
        let mut output = Output::new(app_id);
        output.verification_pass = verification_pass;
        let mut login = LoginOutput::default();
        loop {
            match run.read().await {
                Ok(Some(bytes)) => {
                    let progress = download_progress(&mut output, &mut login, &bytes)?;
                    report_change(context, &mut previous, progress).await;
                }
                Ok(None) => break,
                Err(_) => {
                    return Err(error(
                        CallCode::OutcomeUnknown,
                        "SteamCMD 下载输出中断；请核对原进程与部署目录",
                    ));
                }
            }
        }
        let exit = run.wait().await.map_err(|_| {
            error(
                CallCode::OutcomeUnknown,
                "未收到原 SteamCMD 下载进程退出回执",
            )
        })?;
        download_result(output, exit)
    };
    match until_cancelled(work, context.cancelled()).await {
        Some(Ok(())) => Ok(()),
        Some(Err(failure)) => Err(stop(run, failure).await),
        None => Err(stop(run, context.complete_cancelled()).await),
    }
}

fn download_result(output: Output, exit: i32) -> Result<(), CallError> {
    match output.finish(exit == 0) {
        Ok(true) => Ok(()),
        Ok(false) => Err(error(
            CallCode::OutcomeUnknown,
            "SteamCMD 已退出，但没有目标 AppID 的完成证据；请核对原安装目录",
        )),
        Err(Rejection::NoSubscription) => Err(error(
            CallCode::Unavailable,
            format!(
                "[STEAM_NO_SUBSCRIPTION] 当前 Steam 登录对该 AppID 没有下载权限；请显式选择有权账号（退出码 {exit}）"
            ),
        )),
        Err(Rejection::DiskFull) => Err(error(
            CallCode::Unavailable,
            format!(
                "[STEAM_DISK_FULL] SteamCMD 报告磁盘空间不足；请检查工具和游戏目录所在存储（退出码 {exit}）"
            ),
        )),
        Err(Rejection::DiskWrite) => Err(error(
            CallCode::Unavailable,
            format!(
                "[STEAM_DISK_WRITE] SteamCMD 报告磁盘写入失败；请检查节点存储后重试（退出码 {exit}）"
            ),
        )),
        Err(Rejection::AccessDenied) => Err(error(
            CallCode::Unavailable,
            format!(
                "[STEAM_ACCESS_DENIED] SteamCMD 报告访问被拒绝；请检查工具及游戏目录权限（退出码 {exit}）"
            ),
        )),
        Err(Rejection::MissingConfiguration) => Err(error(
            CallCode::Unavailable,
            format!(
                "[STEAM_MISSING_CONFIGURATION] SteamCMD 报告目标应用缺少配置；文件已保留，请核对原任务后再决定是否重试（退出码 {exit}）"
            ),
        )),
        Err(Rejection::Install) => Err(error(
            CallCode::Internal,
            format!(
                "[STEAM_INSTALL_FAILED] SteamCMD 下载或校验失败（退出码 {exit}），部分文件已保留"
            ),
        )),
        Err(reason) => {
            let mut failure = rejected(reason, true);
            failure.message.push_str(&format!("（退出码 {exit}）"));
            Err(failure)
        }
    }
}

async fn report(context: &TaskContext, sample: TaskProgress) {
    if let Some(task_id) = context.task_id.as_ref() {
        let _ = context.tasks.report_progress(task_id, sample).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ANONYMOUS: &[u8] = b"Connecting anonymously to Steam Public...\x1b[0mOK\r\n\x1b[0mWaiting for client config...\x1b[0mOK\r\n\x1b[0mWaiting for user info...\x1b[0mOK\r\n\x1b[0m";

    #[test]
    fn verification_waits_for_complete_login_and_does_not_invent_progress() {
        for chunk_size in [1, 7, ANONYMOUS.len()] {
            let mut output = Output::new(NonZeroU32::new(2394010).unwrap());
            output.verification_pass = true;
            let mut login = LoginOutput::default();
            let mut read = |bytes: &[u8]| {
                download_progress(&mut output, &mut login, bytes)
                    .ok()
                    .unwrap()
            };
            assert_eq!(read(b"[  0%] Verifying installation...\r\n"), None);
            assert_eq!(read(b"Waiting for client config...OK\r\nOK\r\n"), None);
            let events: Vec<_> = ANONYMOUS.chunks(chunk_size).filter_map(&mut read).collect();
            assert_eq!(events, [sample("waitingForVerification")]);
            assert_eq!(read(b"Suspended\r\nWaiting for user info...OK\r\n"), None);
            assert_eq!(
                read(b" Update state (0x3) reconfiguring, progress: 0.00 (0 / 0)\r"),
                Some(sample("preparing"))
            );
            assert_eq!(output.finish(true), Ok(false));
        }
    }

    #[test]
    fn app_info_in_login_frame_cannot_hide_verification_or_fake_its_result() {
        for end in [b"".as_slice(), b"\"\r\n"] {
            let mut output = Output::new(NonZeroU32::new(2394010).unwrap());
            output.verification_pass = true;
            let mut login = LoginOutput::default();
            let mut read = |bytes: &[u8]| {
                download_progress(&mut output, &mut login, bytes)
                    .ok()
                    .unwrap()
            };
            let frame = [ANONYMOUS, b"\t\"name\"\t\"FAILED (Invalid Password)", end].concat();
            assert_eq!(read(&frame), Some(sample("waitingForVerification")));
            if end.is_empty() {
                assert_eq!(read(b"\"\r\n"), None);
            }
            let bytes = b"Update state (0x5) verifying install, progress: 15.00 (15 / 100)\r\n";
            let event = read(bytes).unwrap();
            assert_eq!(
                (event.phase.as_str(), event.bytes_transferred),
                ("verifying", 15)
            );
            assert_eq!(output.finish(true), Ok(false));
        }
    }

    #[test]
    fn verification_keeps_work_counts_over_merged_or_later_startup_lines() {
        let mut output = Output::new(NonZeroU32::new(2394010).unwrap());
        output.verification_pass = true;
        let mut login = LoginOutput::default();
        let mut read = |bytes: &[u8]| {
            download_progress(&mut output, &mut login, bytes)
                .ok()
                .unwrap()
        };
        assert_eq!(
            read(b"Waiting for user info...Waiting for compat in post-logon took: 0.012sOK"),
            None
        );
        let actual = read(b"\r\n Update state (0x5) verifying install, progress: 15.00 (15 / 100)\r\nLoading Steam API...OK\n").unwrap();
        assert_eq!(actual.phase, "verifying");
        assert_eq!(
            (actual.bytes_transferred, actual.total_bytes),
            (15, Some(100))
        );
        assert_eq!(read(b"Connecting anonymously to Steam Public..."), None);
        let repair =
            read(b"OK\n Update state (0x61) downloading, progress: 20.00 (5 / 25)\r").unwrap();
        assert_eq!(repair.phase, "downloading");
        assert_eq!(
            (repair.bytes_transferred, repair.total_bytes),
            (5, Some(25))
        );
        assert_eq!(read(b"Unloading Steam API...OK\n"), None);
    }

    #[test]
    fn ordinary_downloads_keep_the_existing_startup_phases() {
        let mut output = Output::new(NonZeroU32::new(2394010).unwrap());
        let mut login = LoginOutput::default();
        let mut read = |bytes: &[u8]| {
            download_progress(&mut output, &mut login, bytes)
                .ok()
                .unwrap()
        };
        assert_eq!(read(ANONYMOUS), Some(sample("connecting")));
        assert_eq!(
            read(b"Loading Steam API...OK\r\n"),
            Some(sample("loadingSteamAPI"))
        );
    }

    #[test]
    fn missing_configuration_reports_only_the_fixed_reason_and_exit_code() {
        let mut output = Output::new(NonZeroU32::new(2394010).unwrap());
        output
            .read(b"https://example.invalid/private\r\nSuccess! App '2394010' fully installed.\n");
        output.read(b"ERROR! Failed to install app '2394010' (Missing configuration)");
        let error = download_result(output, 8).unwrap_err();
        assert!(error.message.starts_with("[STEAM_MISSING_CONFIGURATION]"));
        assert!(error.message.ends_with("（退出码 8）"));
        assert!(!error.message.contains("example.invalid"));
        assert!(!error.message.contains("2394010"));
    }

    #[test]
    fn authentication_requires_a_terminal_marker_and_classifies_only_proven_refusals() {
        for cached in [false, true] {
            let mut output = LoginOutput::default();
            output.read(b"Waiting for confirmation...OK\r\n");
            let unknown = authentication_result(&mut output, 0, false, cached).unwrap_err();
            assert!(matches!(unknown.code, CallCode::OutcomeUnknown));
            output.read(
                b"Waiting for user info...Waiting for compat in post-logon took: 0.050591sOK\r\n",
            );
            assert!(authentication_result(&mut output, 0, false, cached).is_ok());
            assert!(authentication_result(&mut output, 0, true, cached).is_err());
            let failed = authentication_result(&mut output, 8, false, cached).unwrap_err();
            assert!(failed.message.starts_with("[STEAM_AUTH_PROCESS_FAILED]"));
            assert!(failed.message.contains("退出码 8"));

            let mut refusal = LoginOutput::default();
            refusal.read(b"FAILED (Invalid Login Auth Code)\r\n");
            let rejected = authentication_result(&mut refusal, 0, false, cached).unwrap_err();
            assert!(matches!(rejected.code, CallCode::Unavailable));
            assert!(rejected.message.starts_with(if cached {
                "[STEAM_AUTH_REQUIRED]"
            } else {
                "[STEAM_AUTH_REJECTED]"
            }));
        }
    }

    #[tokio::test(start_paused = true)]
    async fn long_running_work_has_no_execution_deadline_and_can_still_be_cancelled() {
        let (cancel, signal) = oneshot::channel();
        let running = tokio::spawn(until_cancelled(std::future::pending::<()>(), async {
            let _ = signal.await;
        }));
        tokio::task::yield_now().await;
        tokio::time::advance(Duration::from_secs(48 * 3600)).await;
        tokio::task::yield_now().await;
        assert!(!running.is_finished());
        cancel.send(()).unwrap();
        assert_eq!(running.await.unwrap(), None);
        assert_eq!(
            until_cancelled(async { 7 }, std::future::pending()).await,
            Some(7)
        );
    }
}
