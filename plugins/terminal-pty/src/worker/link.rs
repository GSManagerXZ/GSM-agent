use crate::{
    ipc::{self, IpcDisposition, IpcError},
    model::{ErrorCode, PROTOCOL_VERSION, Request, Response},
    owner::{self, OwnerProbe, OwnerState},
};
use anyhow::{Context, Result, bail, ensure};
use gsm_plugin_sdk::{CallCode, CallError, StreamCode, StreamError};
use std::{
    fmt,
    fs::OpenOptions,
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::time::{Instant, sleep};
use uuid::Uuid;

#[derive(Clone)]
pub(super) struct Link {
    state: PathBuf,
    node_id: Uuid,
    owner_id: Uuid,
}

impl Link {
    pub(super) fn owner_id(&self) -> Uuid {
        self.owner_id
    }

    pub(super) async fn request(&self, request: Request) -> Result<Response, Failure> {
        let mutating = matches!(
            request,
            Request::Create { .. }
                | Request::Stop { .. }
                | Request::Input { .. }
                | Request::Resize { .. }
                | Request::RetireIfIdle { .. }
        );
        // IPC 在同一连接核对持久所有者，每条非握手回执还必须与请求 ID 相符。
        let response = ipc::request(&self.state, self.node_id, Some(self.owner_id), request)
            .await
            .map_err(|error| Failure::transport(error, mutating))?;
        match response {
            Response::Error { code, message, .. } => Err(Failure::runner(code, message)),
            response => Ok(response),
        }
    }

    pub(super) async fn monitor(&self) -> Result<()> {
        const STATUS_INTERVAL: Duration = Duration::from_secs(3);
        const FAILURE_LIMIT: usize = 3;
        let mut failures = 0;
        loop {
            sleep(STATUS_INTERVAL).await;
            match tokio::time::timeout(STATUS_INTERVAL, self.request(Request::Status)).await {
                Ok(Ok(Response::Status {
                    protocol,
                    node_id,
                    owner_id,
                    ..
                })) if protocol == PROTOCOL_VERSION
                    && node_id == self.node_id
                    && owner_id == self.owner_id =>
                {
                    failures = 0;
                }
                Ok(Ok(Response::Status { .. })) => {
                    bail!("PTY Runner 身份已变化；撤回终端流能力，不启动替代所有者")
                }
                _ => {
                    failures += 1;
                    ensure!(
                        failures < FAILURE_LIMIT,
                        "无法确认原 PTY Runner 连续在线；撤回终端流能力，不启动替代所有者"
                    );
                }
            }
        }
    }

    pub(super) async fn retire(&self) -> Result<()> {
        match self
            .request(Request::RetireIfIdle {
                request_id: Uuid::new_v4(),
            })
            .await?
        {
            Response::RetireResult {
                owner_id,
                retired: true,
                active_runs,
                ..
            } if owner_id == self.owner_id && active_runs.is_empty() => Ok(()),
            Response::RetireResult {
                owner_id,
                retired: false,
                active_runs,
                ..
            } if owner_id == self.owner_id => {
                bail!("PTY Runner 仍持有活动会话，不能退役：{active_runs:?}")
            }
            _ => bail!("PTY Runner 退役回执与所有者不匹配"),
        }
    }
}

pub(super) async fn wait_retired(
    state: &Path,
    node_id: Uuid,
    owner_id: Uuid,
    deadline: Instant,
) -> Result<()> {
    // 只打开现存锁，不创建替代锁；持有激活锁的调用方阻止新 Runner 认领。
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .open(state.join("terminal-pty/runner.lock"))
        .context("找不到原 PTY Runner 的生命周期锁")?;
    loop {
        match file.try_lock() {
            Ok(()) => break,
            Err(std::fs::TryLockError::WouldBlock) if Instant::now() < deadline => {
                sleep(Duration::from_millis(50)).await
            }
            Err(error) => return Err(error).context("无法确认 PTY Runner 已释放独占锁"),
        }
    }
    let claim = owner::read_owner(state)?.context("退役后缺少原 Runner 身份记录")?;
    ensure!(
        claim.protocol == PROTOCOL_VERSION
            && claim.node_id == node_id
            && claim.owner_id == owner_id
            && claim.state == OwnerState::Stopped,
        "原 PTY Runner 未确认干净退役，不能清理"
    );
    Ok(())
}

pub(super) async fn endpoint_absent(
    state: &Path,
    node_id: Uuid,
    deadline: Instant,
) -> Result<bool> {
    tokio::time::timeout_at(deadline, ipc::endpoint_absent(state, node_id))
        .await
        .context("检查旧 Runner 端点超时，不能确认异常退役")?
        .context("无法确认旧 Runner 端点不存在，不能异常退役")
}

pub(super) fn lock_previous_runner(state: &Path) -> Result<owner::RunnerLock> {
    owner::try_lock_runner(state)?.context("旧 Runner 的生命周期锁仍被持有，不能异常退役")
}

pub(super) fn verify_loss(claim: &owner::OwnerRecord, diagnostic: &Path) -> Result<()> {
    use std::io::Read;
    let metadata = std::fs::symlink_metadata(diagnostic).context("缺少保留的旧 Runner 遗失诊断")?;
    ensure!(
        metadata.is_file() && metadata.len() <= 8192,
        "旧 Runner 遗失诊断不是普通小文件"
    );
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        ensure!(
            metadata.file_attributes() & 0x400 == 0,
            "旧 Runner 遗失诊断不能是重解析点"
        );
    }
    let mut bytes = Vec::new();
    std::fs::File::open(diagnostic)?
        .take(8193)
        .read_to_end(&mut bytes)?;
    ensure!(bytes.len() <= 8192, "旧 Runner 遗失诊断过大");
    let proof: owner::LostOwnerDiagnostic =
        serde_json::from_slice(&bytes).context("旧 Runner 遗失诊断格式错误")?;
    ensure!(
        proof.protocol == claim.protocol
            && proof.node_id == claim.node_id
            && proof.owner_id == claim.owner_id
            && proof.pid == claim.pid
            && proof.started_at_unix_ms == claim.started_at_unix_ms
            && !proof.reason.trim().is_empty(),
        "保留的旧 Runner 遗失诊断不属于该所有者"
    );
    #[cfg(target_os = "linux")]
    ensure!(
        proof.boot == claim.boot,
        "旧 Runner 遗失诊断的启动身份不匹配"
    );
    Ok(())
}

pub(super) async fn probe(state: &Path, node_id: Uuid) -> Result<Option<Link>> {
    probe_once(state, node_id, false).await
}

pub(super) async fn probe_starting(
    state: &Path,
    node_id: Uuid,
    deadline: Instant,
) -> Result<Option<Link>> {
    tokio::time::timeout_at(deadline, probe_once(state, node_id, true))
        .await
        .context("等待 Runner IPC 就绪超时，启动结果未确认")?
}

async fn probe_once(state: &Path, node_id: Uuid, starting: bool) -> Result<Option<Link>> {
    match owner::probe_owner(state, node_id).await {
        OwnerProbe::Absent => Ok(None),
        OwnerProbe::Retired { .. } => Ok(None),
        OwnerProbe::Lost {
            owner_id,
            diagnostic,
        } => {
            let claim = owner::read_owner(state)?.context("旧 Runner 遗失状态记录消失")?;
            ensure!(
                claim.owner_id == owner_id
                    && claim.node_id == node_id
                    && claim.protocol == PROTOCOL_VERSION
                    && claim.state == OwnerState::Lost,
                "旧 Runner 遗失状态与持久身份不一致"
            );
            verify_loss(&claim, &diagnostic)?;
            Ok(None)
        }
        OwnerProbe::Online { owner_id, protocol } => {
            ensure!(
                protocol == PROTOCOL_VERSION && !owner_id.is_nil(),
                "PTY Runner 协议或持久身份不匹配"
            );
            Ok(Some(Link {
                state: state.into(),
                node_id,
                owner_id,
            }))
        }
        OwnerProbe::Unknown { reason } => {
            // starting 只用于已有启动意图时的等待，不会据此新开所有者。
            if starting
                && owner::read_owner(state)?.is_some_and(|claim| {
                    claim.protocol == PROTOCOL_VERSION
                        && claim.node_id == node_id
                        && !claim.owner_id.is_nil()
                        && claim.state == OwnerState::Starting
                })
            {
                return Ok(None);
            }
            bail!("原 PTY Runner 身份或连接不能确认；不视为不存在：{reason}")
        }
    }
}

#[derive(Debug)]
pub(super) struct Failure {
    code: FailureCode,
    message: String,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum FailureCode {
    Invalid,
    NotFound,
    Unavailable,
    Unknown,
    Internal,
}

impl Failure {
    pub(super) fn invalid(message: impl Into<String>) -> Self {
        Self::new(FailureCode::Invalid, message)
    }
    pub(super) fn not_found(message: impl Into<String>) -> Self {
        Self::new(FailureCode::NotFound, message)
    }
    pub(super) fn unknown(message: impl Into<String>) -> Self {
        Self::new(FailureCode::Unknown, message)
    }
    pub(super) fn internal(message: impl Into<String>) -> Self {
        Self::new(FailureCode::Internal, message)
    }
    pub(super) fn unexpected(action: &str) -> Self {
        Self::internal(format!("{action}时 Runner 回执与请求不匹配"))
    }
    pub(super) fn is_unknown(&self) -> bool {
        self.code == FailureCode::Unknown
    }
    pub(super) fn with_context(mut self, context: impl AsRef<str>) -> Self {
        self.message = format!("{}：{}", context.as_ref(), self.message);
        self
    }

    fn new(code: FailureCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    fn transport(error: IpcError, mutating: bool) -> Self {
        if mutating && matches!(error.disposition, IpcDisposition::OutcomeUnknown) {
            Self::unknown(format!("已派发的 PTY 操作结果未知，勿盲目重放：{error}"))
        } else {
            Self::new(
                FailureCode::Unavailable,
                format!("无法与原 PTY Runner 核对结果：{error}"),
            )
        }
    }

    fn runner(code: ErrorCode, message: String) -> Self {
        let code = match code {
            ErrorCode::InvalidArgument | ErrorCode::Conflict | ErrorCode::AlreadyExists => {
                FailureCode::Invalid
            }
            ErrorCode::NotFound => FailureCode::NotFound,
            ErrorCode::Unavailable | ErrorCode::ProtocolMismatch => FailureCode::Unavailable,
            ErrorCode::Internal => FailureCode::Internal,
            #[allow(unreachable_patterns)]
            _ => FailureCode::Unknown,
        };
        Self::new(code, format!("PTY Runner 拒绝或未完成操作：{message}"))
    }

    pub(super) fn into_call(self) -> CallError {
        let code = match self.code {
            FailureCode::Invalid => CallCode::InvalidArgument,
            FailureCode::NotFound => CallCode::NotFound,
            FailureCode::Unavailable => CallCode::Unavailable,
            FailureCode::Unknown => CallCode::OutcomeUnknown,
            FailureCode::Internal => CallCode::Internal,
        };
        CallError {
            code,
            message: self.message,
        }
    }

    pub(super) fn into_stream(self) -> StreamError {
        let code = match self.code {
            FailureCode::Invalid => StreamCode::InvalidArgument,
            FailureCode::NotFound => StreamCode::NotFound,
            FailureCode::Unavailable | FailureCode::Unknown => StreamCode::Unavailable,
            FailureCode::Internal => StreamCode::Internal,
        };
        StreamError {
            code,
            message: self.message,
        }
    }
}

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}
impl std::error::Error for Failure {}
