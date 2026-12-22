use crate::{
    auth_output::LoginOutput,
    challenge::{Kind, Secret, Session},
    steamcmd::{Output, Rejection, sample},
    vdf::AppBranchesParser,
};
use gsm_plugin_sdk::{CallCode, CallError, TaskContext, TaskProgress};
use std::{num::NonZeroU32, time::Duration};
use tokio::{
    sync::oneshot,
    time::{Instant, timeout_at},
};

pub(crate) enum Run {
    Host(crate::host::Run),
    #[cfg(target_os = "linux")]
    Docker(crate::linux::Run),
}

impl Run {
    async fn read(&mut self) -> anyhow::Result<Option<zeroize::Zeroizing<Vec<u8>>>> {
        match self {
            Self::Host(run) => run.read().await,
            #[cfg(target_os = "linux")]
            Self::Docker(run) => run.read().await,
        }
    }

    async fn write_secret(&mut self, secret: Secret) -> anyhow::Result<()> {
        match self {
            Self::Host(run) => run.write_secret(secret).await,
            #[cfg(target_os = "linux")]
            Self::Docker(run) => run.write_secret(secret).await,
        }
    }

    async fn wait(&mut self) -> anyhow::Result<i32> {
        match self {
            Self::Host(run) => run.wait().await,
            #[cfg(target_os = "linux")]
            Self::Docker(run) => run.wait().await,
        }
    }

    async fn stop(&mut self) -> anyhow::Result<()> {
        match self {
            Self::Host(run) => run.stop().await,
            #[cfg(target_os = "linux")]
            Self::Docker(run) => run.stop().await,
        }
    }
}

/// 单次停机确认的上限；只读分支查询还同时受总预算剩余时间约束。
pub(crate) const CLEANUP_LIMIT: Duration = Duration::from_secs(20);
/// 只读的分支查询有总时长上限；下载和认证仍由 SteamCMD 决定时长。
pub(crate) const BRANCHES_LIMIT: Duration = Duration::from_secs(90);
/// 为分支查询停机确认预留的预算；执行阶段提前截止，避免在总预算外叠加清理超时。
pub(crate) const BRANCHES_STOP_RESERVE: Duration = Duration::from_secs(15);

/// 分支查询的统一总预算：覆盖预检、准备、启动、读取与停机确认，不额外叠加清理时间。
#[derive(Clone, Copy, Debug)]
pub(crate) struct BranchBudget {
    run_deadline: Instant,
    deadline: Instant,
}

impl BranchBudget {
    pub(crate) fn for_branches(start: Instant) -> Self {
        let deadline = start + BRANCHES_LIMIT;
        Self {
            run_deadline: deadline - BRANCHES_STOP_RESERVE,
            deadline,
        }
    }

    /// 预检、准备、启动与读取共用的截止点；之后留出预留时间完成停机确认。
    pub(crate) fn run_deadline(&self) -> Instant {
        self.run_deadline
    }

    /// 整个分支查询（含停机确认）的绝对截止点。
    #[cfg(test)]
    pub(crate) fn deadline(&self) -> Instant {
        self.deadline
    }

    /// 停机确认截止点：不超过单次清理上限，也绝不超过总预算剩余时间。
    pub(crate) fn stop_deadline(&self, now: Instant) -> Instant {
        (now + CLEANUP_LIMIT).min(self.deadline)
    }

    pub(crate) fn expired_for_run(&self, now: Instant) -> bool {
        now >= self.run_deadline
    }
}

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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Interrupt {
    Cancelled,
    Expired,
}

/// 三种结束方式互斥，调用方不必处理不可能的组合。
#[derive(Debug, PartialEq)]
pub(crate) enum Progress<T> {
    Done(T),
    Interrupted(Interrupt),
}

// 返回时 `work` 已被丢弃，调用方可重新取得 `Run` 完成停机。
pub(crate) async fn until_interrupted<T>(
    work: impl Future<Output = T>,
    cancel: impl Future<Output = ()>,
    deadline: Instant,
) -> Progress<T> {
    tokio::select! {
        result = work => Progress::Done(result),
        _ = cancel => Progress::Interrupted(Interrupt::Cancelled),
        _ = tokio::time::sleep_until(deadline) => Progress::Interrupted(Interrupt::Expired),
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
            Rejection::Authentication | Rejection::InvalidCredentials if cached => {
                "[STEAM_AUTH_REQUIRED] SteamCMD 无法使用缓存免交互登录；请重新认证此账号"
            }
            Rejection::InvalidCredentials => {
                "[STEAM_LOGIN_CREDENTIALS_INVALID] Steam 账号或密码错误；请核对后重新认证，不要重发原输入"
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

fn authentication_prompt(
    output: &mut LoginOutput,
    bytes: &[u8],
    cached: bool,
) -> Result<Option<Kind>, CallError> {
    let prompt = output.read(bytes);
    if let Some(reason) = output.failure {
        return Err(rejected(reason, cached));
    }
    // 同帧终态只能消解交互登录中已满足的手机批准，不能证明缓存免交互或已应答输入。
    if let Some(kind) = prompt
        && (cached || output.logged_in() && kind != Kind::DeviceApproval)
    {
        return Err(rejected(Rejection::Authentication, cached));
    }
    Ok(prompt.filter(|_| !output.logged_in()))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AuthReceipt {
    Confirmed,
    VerifyOnly,
}

pub(crate) enum AuthMode<'a> {
    Login { session: &'a Session, fresh: bool },
    Cache(AuthReceipt),
}

fn finish_authentication(
    output: &mut LoginOutput,
    exit: i32,
    pending: bool,
    cache: Option<AuthReceipt>,
    fresh: bool,
    previous: Option<Kind>,
) -> Result<AuthReceipt, CallError> {
    let cached = cache.is_some();
    let authenticated = output.authenticated(exit);
    if (fresh || cache == Some(AuthReceipt::VerifyOnly))
        && output.user_timed_out()
        && output.failure.is_none()
    {
        return Err(rejected(Rejection::Connection, cached));
    }
    if authenticated
        && !pending
        && (cache != Some(AuthReceipt::VerifyOnly) || output.strict_user_info())
    {
        return Ok(AuthReceipt::Confirmed);
    }
    if let Some(reason) = output.failure {
        return Err(rejected(reason, cached));
    }
    if exit == 0 {
        if !cached
            && fresh
            && previous == Some(Kind::DeviceApproval)
            && !pending
            && output.mobile_candidate()
        {
            return Ok(AuthReceipt::VerifyOnly);
        }
        return Err(error(
            CallCode::OutcomeUnknown,
            format!(
                "SteamCMD 正常退出但未提供可核实的登录终态；请查询原任务，不要重放认证 [STEAM_AUTH_RECEIPT_UNRECOGNIZED] {}",
                output.receipt_diagnostic(pending, cached)
            ),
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

pub(crate) fn branch_list_timeout() -> CallError {
    error(
        CallCode::Unavailable,
        format!(
            "[STEAM_BRANCH_LIST_TIMEOUT] Steam 公开分支查询未能在 {} 秒总预算内完成（含停机确认），已停止本次查询；请稍后重试",
            BRANCHES_LIMIT.as_secs()
        ),
    )
}

async fn stop_until(
    cleanup: impl Future<Output = anyhow::Result<()>>,
    deadline: Instant,
    prior: CallError,
) -> CallError {
    match timeout_at(deadline, cleanup).await {
        Ok(Ok(())) => prior,
        _ => error(
            CallCode::OutcomeUnknown,
            "不能确认 SteamCMD 原进程已停止；请查询原任务，不要重新提交",
        ),
    }
}

async fn stop_with(
    cleanup: impl Future<Output = anyhow::Result<()>>,
    prior: CallError,
) -> CallError {
    stop_until(cleanup, Instant::now() + CLEANUP_LIMIT, prior).await
}

pub(crate) async fn stop(run: &mut Run, prior: CallError) -> CallError {
    stop_with(run.stop(), prior).await
}

fn policy_exit(run: &Run, exit: i32) -> Result<(), CallError> {
    #[cfg(target_os = "linux")]
    if matches!(run, Run::Host(_)) && matches!(exit, 126 | 127) {
        return Err(error(
            CallCode::Unavailable,
            format!(
                "[STEAM_LINUX_RUNTIME] 宿主 SteamCMD 退出码 {exit}；请检查脚本、执行权限及 Linux 32 位运行库后重试"
            ),
        ));
    }
    if !matches!(run, Run::Host(_)) && exit == 118 {
        return Err(error(
            CallCode::Unavailable,
            "[STEAM_CONFIG_CONFLICT] Steam helper 以 118 退出，未确认私有 SteamCMD 配置；请核对 steam.cfg 归属、权限与镜像后重试",
        ));
    }
    Ok(())
}

pub(crate) async fn preflight(run: &mut Run, context: &TaskContext) -> Result<(), CallError> {
    check_probe(run, context, false).await
}

pub(crate) async fn check_probe(
    run: &mut Run,
    context: &TaskContext,
    bootstrap: bool,
) -> Result<(), CallError> {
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
        Some(Ok(exit)) => policy_exit(run, exit).and_then(|_| match output.finish(exit == 0 || (bootstrap && exit == 7)) {
            // 首次更新可能在重启前退出；这一步只生成候选文件，不等于通过独立探测。
            Ok(false) if bootstrap => Ok(()),
            Ok(true) => Ok(()),
            Err(Rejection::Connection) => Err(rejected(Rejection::Connection, false)),
            _ => Err(error(
                CallCode::Unavailable,
                format!(
                    "[STEAM_PROBE_FAILED] SteamCMD 检测未确认 Steam API 正常加载、卸载和退出（退出码 {exit}）；请检查工具和节点联网后重试"
                ),
            )),
        }),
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

/// 读取 `app_info_print` 的全部输出交给解析器；内存由解析器限制，执行和停机共享统一总预算。
pub(crate) async fn inspect_app_info(
    run: &mut Run,
    app_id: NonZeroU32,
    parser: &mut AppBranchesParser,
    context: &TaskContext,
    budget: BranchBudget,
) -> Result<(), CallError> {
    let work = async {
        let mut output = Output::new(app_id);
        let mut previous = None;
        while let Some(bytes) = run.read().await? {
            parser.feed(&bytes);
            report_change(context, &mut previous, output.read(&bytes)).await;
        }
        let exit = run.wait().await?;
        Ok::<_, anyhow::Error>(policy_exit(run, exit).and_then(|_| inspect_result(output, exit)))
    };
    let outcome = until_interrupted(work, context.cancelled(), budget.run_deadline()).await;
    settle_inspect(
        outcome,
        || context.complete_cancelled(),
        || run.stop(),
        budget,
    )
    .await
}

/// 只读分支查询在流中断、取消或达到执行截点后，按实际剩余总预算限时停机；
/// 只有 `stop()` 在限期内确认进程停止才返回原错误，否则保持 `OutcomeUnknown`。
pub(crate) async fn settle_inspect<F: Future<Output = anyhow::Result<()>>>(
    outcome: Progress<anyhow::Result<Result<(), CallError>>>,
    cancelled: impl FnOnce() -> CallError,
    cleanup: impl FnOnce() -> F,
    budget: BranchBudget,
) -> Result<(), CallError> {
    let prior = match outcome {
        Progress::Done(Ok(result)) => return result,
        Progress::Done(Err(_)) => error(
            CallCode::Unavailable,
            "[STEAM_BRANCH_LIST_FAILED] SteamCMD 应用分支查询回执中断，原查询已停止；请稍后重试",
        ),
        Progress::Interrupted(Interrupt::Cancelled) => cancelled(),
        Progress::Interrupted(Interrupt::Expired) => branch_list_timeout(),
    };
    let stop_deadline = budget.stop_deadline(Instant::now());
    Err(stop_until(cleanup(), stop_deadline, prior).await)
}

fn inspect_result(output: Output, exit: i32) -> Result<(), CallError> {
    match output.finish(exit == 0) {
        Ok(_) => Ok(()),
        Err(Rejection::Connection) => Err(rejected(Rejection::Connection, false)),
        Err(_) => Err(error(
            CallCode::Unavailable,
            format!(
                "[STEAM_BRANCH_LIST_FAILED] SteamCMD 未能完成应用分支查询（退出码 {exit}）；请检查节点网络与 SteamCMD 后重试"
            ),
        )),
    }
}

pub(crate) async fn authenticate(
    run: &mut Run,
    mode: AuthMode<'_>,
    context: &TaskContext,
) -> Result<AuthReceipt, CallError> {
    let (session, fresh, cache) = match mode {
        AuthMode::Login { session, fresh } => (Some(session), fresh, None),
        AuthMode::Cache(receipt) => (None, false, Some(receipt)),
    };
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
                    let prompt = authentication_prompt(&mut output, &chunk, session.is_none())?;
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
        policy_exit(run, exit)?;
        // wait 已确认原进程退出，且私有会话或 Docker helper 已清理。
        finish_authentication(&mut output, exit, pending.is_some(), cache, fresh, previous)
    };
    let result = until_cancelled(authentication, context.cancelled()).await;
    if let Some(session) = session {
        session.clear_prompt();
    }
    match result {
        Some(Ok(receipt)) => Ok(receipt),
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
        policy_exit(run, exit)?;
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

    fn authentication_result(
        output: &mut LoginOutput,
        exit: i32,
        pending: bool,
        cached: bool,
    ) -> Result<AuthReceipt, CallError> {
        finish_authentication(
            output,
            exit,
            pending,
            cached.then_some(AuthReceipt::Confirmed),
            false,
            None,
        )
    }

    const ANONYMOUS: &[u8] = b"Connecting anonymously to Steam Public...\x1b[0mOK\r\n\x1b[0mWaiting for client config...\x1b[0mOK\r\n\x1b[0mWaiting for user info...\x1b[0mOK\r\n\x1b[0m";

    const MIXED: &str = "Please confirm the login in your Steam Mobile app.\r\nWaiting for client config...OK\r\n\x1b[0mWaiting for user info...fixture-unknown\r\n\x1b[0mOK\r\nUnloading Steam API...OK\r\n";

    #[test]
    fn fresh_mobile_sequence_only_requests_verification() {
        let issued = Some(Kind::DeviceApproval);
        for size in 1..=MIXED.len() {
            let mut login = LoginOutput::default();
            let mut approval = false;
            for chunk in MIXED.as_bytes().chunks(size) {
                approval |= matches!(
                    authentication_prompt(&mut login, chunk, false),
                    Ok(Some(Kind::DeviceApproval))
                );
                assert!(!login.logged_in());
            }
            assert!(approval);
            assert_eq!(
                finish_authentication(&mut login, 0, false, None, true, issued).ok(),
                Some(AuthReceipt::VerifyOnly)
            );
            assert!(!login.logged_in());
            assert!(finish_authentication(&mut login, 0, false, None, true, None).is_err());
            for (exit, pending, fresh) in [(8, false, true), (0, true, true), (0, false, false)] {
                let err = finish_authentication(&mut login, exit, pending, None, fresh, issued)
                    .unwrap_err();
                assert!(!err.message.contains("fixture-unknown"));
            }
        }
        for (from, to) in [
            ("Please confirm the login in your Steam Mobile app.", ""),
            ("Waiting for client config...OK", "OK"),
            ("Waiting for user info", "prefix Waiting for user info"),
            ("fixture-unknown", "fixture-unknown OK"),
            ("fixture-unknown", "FAILED. Timed out."),
            ("fixture-unknown", "ERROR (Timeout)"),
            ("fixture-unknown", "fixture-unknown\r\ninterrupted"),
            ("\x1b[0mOK", "OK extra"),
            ("Unloading Steam API...OK", ""),
            (
                "Unloading Steam API...OK",
                "Unloading Steam API...OK\nFAILED (Invalid Password)",
            ),
            (
                "Unloading Steam API...OK",
                "Unloading Steam API...OK\nWaiting for client config...OK",
            ),
        ] {
            let mut login = LoginOutput::default();
            login.read(MIXED.replace(from, to).as_bytes());
            assert!(finish_authentication(&mut login, 0, false, None, true, issued).is_err());
        }
        for noise in [b"\xff\n".as_slice(), &[b'x'; 513], b"\x1b["] {
            let mut login = LoginOutput::default();
            login.read(MIXED.as_bytes());
            login.read(noise);
            assert!(finish_authentication(&mut login, 0, false, None, true, issued).is_err());
        }
        let mut early = LoginOutput::default();
        early.read(b"Logged in OK\r\nWaiting for user info...FAILED. Timed out.\r\nOK\r\n");
        assert!(finish_authentication(&mut early, 0, false, None, true, None).is_err());
    }

    #[test]
    fn strict_cache_requires_user_info_without_challenges_or_failures() {
        for (frame, success) in [
            ("Waiting for user info...OK\n", true),
            ("Waiting for user info... OK", true),
            ("Waiting for user info...\r\nOK", true),
            (
                "Waiting for user info...Waiting for compat in post-logon took: 0.050591sOK\n",
                true,
            ),
            ("Logged in OK\n", false),
            (
                "Logged in OK\r\nWaiting for user info...FAILED. Timed out.\r\nOK\r\n",
                false,
            ),
            ("Waiting for user info...fixture-unknown\r\nOK\r\n", false),
            (
                "Waiting for user info...OK\nFAILED (Invalid Password)\n",
                false,
            ),
            ("Waiting for user info...OK\nPassword:\n", false),
            (MIXED, false),
        ] {
            for size in [1, 7, frame.len()] {
                let mut login = LoginOutput::default();
                let clean = frame.as_bytes().chunks(size).all(|chunk| {
                    matches!(authentication_prompt(&mut login, chunk, true), Ok(None))
                });
                let result = finish_authentication(
                    &mut login,
                    0,
                    false,
                    Some(AuthReceipt::VerifyOnly),
                    false,
                    None,
                );
                assert_eq!(
                    clean && result.ok() == Some(AuthReceipt::Confirmed),
                    success
                );
            }
        }
        let mut existing = LoginOutput::default();
        existing.read(b"Logged in OK\n");
        assert!(authentication_result(&mut existing, 0, false, true).is_ok());
    }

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
    fn invalid_credentials_require_a_complete_login_receipt_and_never_echo_it() {
        for line in [
            "Logging in user 'fixture_account' [U:1:0] to Steam Public...ERROR (Invalid Password)",
            "Logging in user 'fixture_account' [U:1:0] to Steam Public...\x1b[31mERROR (Invalid Password)\x1b[0m\r\n",
            "Logging in user 'fixture_account' to Steam Public...FAILED (Invalid Password)\n",
            "Logging in user...FAILED (Invalid Password)",
            "FAILED (Invalid Password)",
        ] {
            for cached in [false, true] {
                let mut output = LoginOutput::default();
                for bytes in line.as_bytes().chunks(1) {
                    assert_eq!(output.read(bytes), None);
                    assert!(matches!(output.phase, None | Some("connecting")));
                }
                if line.ends_with('\n') {
                    assert_eq!(output.failure, Some(Rejection::InvalidCredentials));
                }
                let failure = authentication_result(&mut output, 5, false, cached).unwrap_err();
                assert!(failure.message.starts_with(if cached {
                    "[STEAM_AUTH_REQUIRED]"
                } else {
                    "[STEAM_LOGIN_CREDENTIALS_INVALID]"
                }));
                for text in [
                    "fixture_account",
                    "Logging in user",
                    "[U:1:0]",
                    "Invalid Password",
                ] {
                    assert!(!failure.message.contains(text));
                }
            }
            let mut download = Output::new(NonZeroU32::new(123).unwrap());
            download.read(line.as_bytes());
            assert!(
                download_result(download, 5)
                    .unwrap_err()
                    .message
                    .starts_with("[STEAM_AUTH_REQUIRED]")
            );
        }
    }

    #[test]
    fn exit_five_and_non_login_text_do_not_identify_credentials() {
        for line in [
            "",
            "ERROR (Invalid Password)",
            "Other...ERROR (Invalid Password)",
            "Logging in user 'fixture_account' [U:1:0] to Steam Public...ERROR (Invalid Password) extra",
            "Logging in user 'fixture_account' [U:1:0] to Steam Public...ERROR (Invalid Password extra)",
            "Logging in user 'fixture_account' [U:1:0] to Steam Public...ERROR (Timeout)",
            "Logging in user 'fixture_account' [U:1:0] to Steam Public...\nERROR (Invalid Password)",
            "\"name\"\t\"Logging in user 'fixture_account' [U:1:0] to Steam Public...ERROR (Invalid Password)\"",
        ] {
            let mut output = LoginOutput::default();
            for bytes in line.as_bytes().chunks(1) {
                output.read(bytes);
            }
            let failure = authentication_result(&mut output, 5, false, false).unwrap_err();
            assert!(failure.message.starts_with("[STEAM_AUTH_PROCESS_FAILED]"));
            assert!(failure.message.contains("退出码 5"));
            assert!(!failure.message.contains("fixture_account"));
        }
        for (line, code) in [
            (
                "That Steam Guard code was invalid.",
                "[STEAM_AUTH_REJECTED]",
            ),
            (
                "Logging in user...FAILED (No Connection)",
                "[STEAM_CONNECTION_FAILED]",
            ),
            ("Other...FAILED (Invalid Password)", "[STEAM_AUTH_REJECTED]"),
        ] {
            let mut output = LoginOutput::default();
            output.read(line.as_bytes());
            let failure = authentication_result(&mut output, 5, false, false).unwrap_err();
            assert!(failure.message.starts_with(code));
        }
    }

    #[test]
    fn split_receipt_does_not_hide_challenges_or_bypass_fresh_cache_verification() {
        let receipt = "Waiting for client config...\r\nOK\r\nWaiting for user info...\r\nOK\r\nUnloading Steam API...\r\nOK\r\n";
        let approval = "Please confirm the login in your Steam Mobile app.";
        for prompt in [approval, "Password:", "Steam Guard code:"] {
            let frame = format!("{prompt}\r\n{receipt}");
            let mut login = LoginOutput::default();
            let result = authentication_prompt(&mut login, frame.as_bytes(), false);
            if prompt == approval {
                assert!(matches!(result, Ok(None)));
                assert!(authentication_result(&mut login, 0, false, false).is_ok());
            } else {
                assert!(result.is_err());
            }
            let mut verify = LoginOutput::default();
            let err = authentication_prompt(&mut verify, frame.as_bytes(), true).unwrap_err();
            assert!(err.message.starts_with("[STEAM_AUTH_REQUIRED]"));

            let mut download = Output::new(NonZeroU32::new(123).unwrap());
            let mut login = LoginOutput::default();
            let err = download_progress(&mut download, &mut login, frame.as_bytes()).unwrap_err();
            assert!(err.message.starts_with("[STEAM_AUTH_REQUIRED]"));
        }
        let mut verify = LoginOutput::default();
        for bytes in receipt.as_bytes().chunks(1) {
            assert!(matches!(
                authentication_prompt(&mut verify, bytes, true),
                Ok(None)
            ));
        }
        assert!(authentication_result(&mut verify, 0, false, true).is_ok());
        assert!(authentication_result(&mut verify, 0, true, true).is_err());
        for cached in [false, true] {
            let mut output = LoginOutput::default();
            let frame = format!("FAILED (Invalid Password)\n{receipt}");
            let err = authentication_prompt(&mut output, frame.as_bytes(), cached).unwrap_err();
            assert!(err.message.starts_with(if cached {
                "[STEAM_AUTH_REQUIRED]"
            } else {
                "[STEAM_LOGIN_CREDENTIALS_INVALID]"
            }));
        }
    }

    #[test]
    fn unknown_receipt_exposes_only_fixed_observations_across_splits() {
        let frame = b"Please confirm the login in your Steam Mobile app.\r\nWaiting for confirmation...OK\r\n\x1b[0mWaiting for client config...\x1b[0mOK\r\nfixture-account Waiting for user info...OK fixture-password\r\nUnloading Steam API...\r\n\x1b[32mOK\x1b[0m";
        for size in 1..=frame.len() {
            let mut output = LoginOutput::default();
            for bytes in frame.chunks(size) {
                assert!(authentication_prompt(&mut output, bytes, false).is_ok());
            }
            let err = authentication_result(&mut output, 0, false, false).unwrap_err();
            assert!(matches!(err.code, CallCode::OutcomeUnknown));
            assert_eq!(
                err.message,
                "SteamCMD 正常退出但未提供可核实的登录终态；请查询原任务，不要重放认证 [STEAM_AUTH_RECEIPT_UNRECOGNIZED] mode=interactive pending=false approval=true terminal=false client=SameOk user=MixedOk unload=NextOk standalone_ok=true discarded=false invalid_utf8=false open_escape=false user_shape=Prefixed compat=false"
            );
        }
    }

    #[test]
    fn user_shape_never_promotes_mixed_text_to_success() {
        for (line, expected) in [
            ("OK", "Missing compat=false"),
            (
                "Waiting for user info...OK fixture-log",
                "AfterOk compat=false",
            ),
            (
                "Waiting for user info...fixture-log OK",
                "BeforeOk compat=false",
            ),
            (
                "Waiting for user info...Waiting for compat in post-logon took: fixture-log\x1b[0mOK",
                "BeforeOk compat=true",
            ),
        ] {
            for size in [1, 7, line.len()] {
                let mut output = LoginOutput::default();
                for chunk in line.as_bytes().chunks(size) {
                    output.read(chunk);
                }
                let err = authentication_result(&mut output, 0, false, false).unwrap_err();
                assert!(matches!(err.code, CallCode::OutcomeUnknown));
                assert!(err.message.ends_with(&format!("user_shape={expected}")));
                assert!(!err.message.contains("fixture-log"));
            }
        }
    }

    #[test]
    fn incomplete_cache_lines_and_pending_input_remain_unknown() {
        let frame = [
            b"fixture-log Waiting for client config...\nWaiting for user info...\n".as_slice(),
            &[b'x'; 513],
            b"\n\xff\nOK\n\x1b[",
        ]
        .concat();
        for size in [1, 7, frame.len()] {
            let mut output = LoginOutput::default();
            for bytes in frame.chunks(size) {
                assert!(matches!(
                    authentication_prompt(&mut output, bytes, true),
                    Ok(None)
                ));
            }
            let err = authentication_result(&mut output, 0, false, true).unwrap_err();
            assert!(matches!(err.code, CallCode::OutcomeUnknown));
            assert!(err.message.ends_with("mode=cache pending=false approval=false terminal=false client=Mixed user=Interrupted unload=Missing standalone_ok=true discarded=true invalid_utf8=true open_escape=true user_shape=NoOk compat=false"));
            assert!(!err.message.contains("fixture-log"));
        }
        let mut output = LoginOutput::default();
        output.read(b"Waiting for user info...");
        let err = authentication_result(&mut output, 0, false, false).unwrap_err();
        assert!(err.message.contains("user=Alone"));

        let mut output = LoginOutput::default();
        output.read(b"Waiting for user info...\r\nOK\r\n");
        let err = authentication_result(&mut output, 0, true, false).unwrap_err();
        assert!(matches!(err.code, CallCode::OutcomeUnknown));
        assert!(
            err.message
                .contains("pending=true approval=false terminal=true client=Missing user=NextOk")
        );
    }

    #[test]
    fn anonymous_tty_receipt_and_failures_keep_their_original_results() {
        let tty = b"\x1b[0mWaiting for client config...\x1b[0mOK\r\n\x1b[0mWaiting for user info...\x1b[0mOK\r\n\x1b[0mUnloading Steam API...\x1b[0mOK\r\n";
        for cached in [false, true] {
            for size in [1, 11, tty.len()] {
                let mut output = LoginOutput::default();
                for bytes in tty.chunks(size) {
                    assert!(matches!(
                        authentication_prompt(&mut output, bytes, cached),
                        Ok(None)
                    ));
                }
                assert!(authentication_result(&mut output, 0, false, cached).is_ok());
                let pending = authentication_result(&mut output, 0, true, cached).unwrap_err();
                assert!(pending.message.ends_with("user_shape=ExactOk compat=false"));
                let err = authentication_result(&mut output, 8, false, cached).unwrap_err();
                assert!(matches!(err.code, CallCode::Unavailable));
                assert_eq!(
                    err.message,
                    "[STEAM_AUTH_PROCESS_FAILED] SteamCMD 认证进程以退出码 8 结束，日志未证实具体拒绝原因；请检查工具与节点后重新认证"
                );
                output.read(b"FAILED (Invalid Password)\n");
                let err = authentication_result(&mut output, 0, false, cached).unwrap_err();
                assert!(matches!(err.code, CallCode::Unavailable));
                assert_eq!(
                    err.message,
                    rejected(Rejection::InvalidCredentials, cached).message
                );
            }
        }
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

    #[test]
    fn branch_query_distinguishes_connection_loss_process_failure_and_success() {
        let app = NonZeroU32::new(896660).unwrap();
        let mut clean = Output::new(app);
        // 应用元数据里的引号文本不是 SteamCMD 的失败信号。
        clean.read(
            "\"896660\"\r\n{\r\n\t\"error\"\t\t\"FAILED (No Connection)\"\r\n\t\"line\"\t\t\"ERROR! Failed (Invalid Password)\"\r\n}\r\n".as_bytes(),
        );
        assert!(inspect_result(clean, 0).is_ok());
        let mut offline = Output::new(app);
        offline.read(b"Connecting anonymously to Steam Public...FAILED (No Connection)\r\n");
        let failure = inspect_result(offline, 7).unwrap_err();
        assert!(matches!(failure.code, CallCode::Unavailable));
        assert!(failure.message.starts_with("[STEAM_CONNECTION_FAILED]"));
        let failure = inspect_result(Output::new(app), 8).unwrap_err();
        assert!(matches!(failure.code, CallCode::Unavailable));
        assert!(failure.message.starts_with("[STEAM_BRANCH_LIST_FAILED]"));
        assert!(failure.message.contains("退出码 8"));
        let mut refused = Output::new(app);
        refused
            .read(b"Logging in user 'anonymous' to Steam Public...FAILED (Invalid Password)\r\n");
        let failure = inspect_result(refused, 0).unwrap_err();
        assert!(failure.message.starts_with("[STEAM_BRANCH_LIST_FAILED]"));
        assert!(failure.message.contains("退出码 0"));

        // 未闭合元数据块后出现的真实错误不能被屏蔽，也不能在退出码 0 时误判成功。
        let mut unclosed = Output::new(app);
        unclosed.read(
            b"\"896660\"\r\n{\r\nERROR! Failed to install app '896660' (No subscription)\r\n",
        );
        let failure = inspect_result(unclosed, 0).unwrap_err();
        assert!(matches!(failure.code, CallCode::Unavailable));
        assert!(failure.message.starts_with("[STEAM_BRANCH_LIST_FAILED]"));

        let mut download_unclosed = Output::new(app);
        download_unclosed.read(
            b"\"896660\"\r\n{\r\nERROR! Failed to install app '896660' (No subscription)\r\n",
        );
        let failure = download_result(download_unclosed, 8).unwrap_err();
        assert!(matches!(failure.code, CallCode::Unavailable));
        assert!(failure.message.starts_with("[STEAM_NO_SUBSCRIPTION]"));
    }

    #[tokio::test(start_paused = true)]
    async fn inspect_stream_break_maps_to_unavailable_only_when_stop_confirms_cleanup() {
        let budget = BranchBudget::for_branches(Instant::now());
        let cleaned = settle_inspect(
            Progress::Done(Err(anyhow::anyhow!("stream broken"))),
            || error(CallCode::Cancelled, ""),
            || std::future::ready(Ok(())),
            budget,
        )
        .await
        .unwrap_err();
        assert!(matches!(cleaned.code, CallCode::Unavailable));
        assert!(cleaned.message.starts_with("[STEAM_BRANCH_LIST_FAILED]"));

        let failed_stop = settle_inspect(
            Progress::Done(Err(anyhow::anyhow!("stream broken"))),
            || error(CallCode::Cancelled, ""),
            || std::future::ready(Err(anyhow::anyhow!("reconcile failed"))),
            budget,
        )
        .await
        .unwrap_err();
        assert!(matches!(failed_stop.code, CallCode::OutcomeUnknown));

        // 早期断流时，stop() 受单步 CLEANUP_LIMIT 限制，超时未确认返回 OutcomeUnknown。
        let early_budget = BranchBudget::for_branches(Instant::now());
        let hung_stop = tokio::spawn(settle_inspect(
            Progress::Done(Err(anyhow::anyhow!("stream broken"))),
            || error(CallCode::Cancelled, ""),
            std::future::pending::<anyhow::Result<()>>,
            early_budget,
        ));
        tokio::task::yield_now().await;
        tokio::time::advance(CLEANUP_LIMIT - Duration::from_secs(1)).await;
        tokio::task::yield_now().await;
        assert!(!hung_stop.is_finished());
        tokio::time::advance(Duration::from_secs(1)).await;
        let timeout_stop = hung_stop.await.unwrap().unwrap_err();
        assert!(matches!(timeout_stop.code, CallCode::OutcomeUnknown));
    }

    #[tokio::test(start_paused = true)]
    async fn inspect_cleanup_uses_remaining_overall_budget_without_adding_cleanup_limit() {
        // 1) 执行耗满 run_deadline（75s）后，stop() 仅使用预留的 15s；在 15s 内完成总耗时不超过 90s。
        let start = Instant::now();
        let budget = BranchBudget::for_branches(start);
        assert_eq!(
            budget.run_deadline() - start,
            BRANCHES_LIMIT - BRANCHES_STOP_RESERVE
        );
        assert_eq!(budget.deadline() - start, BRANCHES_LIMIT);

        let running = tokio::spawn(async move {
            let outcome = until_interrupted(
                std::future::pending::<anyhow::Result<Result<(), CallError>>>(),
                std::future::pending(),
                budget.run_deadline(),
            )
            .await;
            settle_inspect(
                outcome,
                || error(CallCode::Cancelled, ""),
                || async {
                    tokio::time::sleep(BRANCHES_STOP_RESERVE - Duration::from_secs(1)).await;
                    Ok(())
                },
                budget,
            )
            .await
        });
        tokio::task::yield_now().await;
        tokio::time::advance(BRANCHES_LIMIT - BRANCHES_STOP_RESERVE).await;
        tokio::task::yield_now().await;
        assert!(!running.is_finished());
        tokio::time::advance(BRANCHES_STOP_RESERVE - Duration::from_secs(1)).await;
        let expired = running.await.unwrap().unwrap_err();
        assert!(matches!(expired.code, CallCode::Unavailable));
        assert!(expired.message.starts_with("[STEAM_BRANCH_LIST_TIMEOUT]"));
        assert_eq!(
            Instant::now() - start,
            BRANCHES_LIMIT - Duration::from_secs(1)
        );

        // 2) 执行耗满 run_deadline 后，若 stop() 挂起，严格在总预算 90s 结束返回 OutcomeUnknown，绝不叠加 20s。
        let start = Instant::now();
        let budget = BranchBudget::for_branches(start);
        let hung = tokio::spawn(async move {
            let outcome = until_interrupted(
                std::future::pending::<anyhow::Result<Result<(), CallError>>>(),
                std::future::pending(),
                budget.run_deadline(),
            )
            .await;
            settle_inspect(
                outcome,
                || error(CallCode::Cancelled, ""),
                std::future::pending::<anyhow::Result<()>>,
                budget,
            )
            .await
        });
        tokio::task::yield_now().await;
        tokio::time::advance(BRANCHES_LIMIT - Duration::from_secs(1)).await;
        tokio::task::yield_now().await;
        assert!(!hung.is_finished());
        tokio::time::advance(Duration::from_secs(1)).await;
        let unknown = hung.await.unwrap().unwrap_err();
        assert!(matches!(unknown.code, CallCode::OutcomeUnknown));
        assert_eq!(Instant::now() - start, BRANCHES_LIMIT);

        // 3) 剩余总预算不足 20s（例如只剩 6s）时断流/取消，stop() 按实际剩余 6s 限时，绝不越过总截止点。
        let start = Instant::now();
        let budget = BranchBudget::for_branches(start);
        tokio::time::advance(BRANCHES_LIMIT - Duration::from_secs(6)).await;
        let tight = tokio::spawn(settle_inspect(
            Progress::Interrupted(Interrupt::Cancelled),
            || error(CallCode::Cancelled, ""),
            std::future::pending::<anyhow::Result<()>>,
            budget,
        ));
        tokio::task::yield_now().await;
        tokio::time::advance(Duration::from_secs(5)).await;
        tokio::task::yield_now().await;
        assert!(!tight.is_finished());
        tokio::time::advance(Duration::from_secs(1)).await;
        let unknown = tight.await.unwrap().unwrap_err();
        assert!(matches!(unknown.code, CallCode::OutcomeUnknown));
        assert_eq!(Instant::now() - start, BRANCHES_LIMIT);
    }

    #[tokio::test(start_paused = true)]
    async fn branch_query_deadline_and_cancellation_interrupt_pending_work() {
        let deadline = || Instant::now() + BRANCHES_LIMIT;
        let (_cancel, signal) = oneshot::channel::<()>();
        let running = tokio::spawn(until_interrupted(
            std::future::pending::<()>(),
            async {
                let _ = signal.await;
            },
            deadline(),
        ));
        tokio::task::yield_now().await;
        tokio::time::advance(BRANCHES_LIMIT - Duration::from_secs(1)).await;
        tokio::task::yield_now().await;
        assert!(!running.is_finished());
        tokio::time::advance(Duration::from_secs(1)).await;
        assert_eq!(
            running.await.unwrap(),
            Progress::Interrupted(Interrupt::Expired)
        );

        let (cancel, signal) = oneshot::channel::<()>();
        let running = tokio::spawn(until_interrupted(
            std::future::pending::<()>(),
            async {
                let _ = signal.await;
            },
            deadline(),
        ));
        tokio::task::yield_now().await;
        cancel.send(()).unwrap();
        assert_eq!(
            running.await.unwrap(),
            Progress::Interrupted(Interrupt::Cancelled)
        );
        assert_eq!(
            until_interrupted(async { 7 }, std::future::pending(), deadline()).await,
            Progress::Done(7)
        );
    }
}
