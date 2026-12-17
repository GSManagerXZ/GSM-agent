use crate::{EncodedFrame, MAX_ACTIVE_CALLS, Object, WorkerFrame};
use serde::{Deserialize, Serialize};
use std::{collections::HashMap, fmt};
use tokio::sync::{mpsc, oneshot, watch};

pub const TASK_PROTOCOL: u32 = 1;
pub const TASK_PROGRESS_PROTOCOL: u32 = 1;
pub const TASK_CANCEL_PROTOCOL: u32 = 1;

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskProgress {
    pub phase: String,
    pub bytes_transferred: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bytes_per_second: Option<u64>,
}

impl TaskProgress {
    pub fn is_valid(&self) -> bool {
        !self.phase.trim().is_empty()
            && self.phase.len() <= 96
            && !self.phase.chars().any(char::is_control)
            && self
                .total_bytes
                .is_none_or(|total| total >= self.bytes_transferred)
    }
}

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskSnapshot {
    pub task_id: String,
    pub plugin_id: String,
    pub action: String,
    pub request_id: String,
    pub state: TaskState,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
    pub plugin_version: String,
    pub generation: Option<u64>,
    pub output: Option<Object>,
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cancellation_requested: Option<bool>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum TaskState {
    Queued,
    Running,
    Succeeded,
    Failed,
    OutcomeUnknown,
    Cancelled,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskError {
    pub code: TaskErrorCode,
    pub message: String,
}

impl fmt::Display for TaskError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for TaskError {}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum TaskErrorCode {
    InvalidArgument,
    NotFound,
    Conflict,
    FailedPrecondition,
    ResourceExhausted,
    Unavailable,
    Internal,
}

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(
    tag = "type",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum TaskRequest {
    Submit {
        action: String,
        request_id: String,
        input: Object,
    },
    Get {
        task_id: String,
    },
    Cancel {
        task_id: String,
    },
}

type Reply = Result<TaskSnapshot, TaskError>;

/// 同一 Worker 实例的任务接口。任务所属插件由宿主从 IPC 连接识别。
#[derive(Clone, Debug)]
pub struct TaskClient {
    sender: mpsc::Sender<Command>,
    progress: Option<(mpsc::Sender<WorkerFrame>, String)>,
}

/// 任务入口的同步和异步处理器都能访问此上下文。
#[derive(Clone, Debug)]
pub struct TaskContext {
    pub tasks: TaskClient,
    /// 仅宿主执行已领取任务时有值；普通调用为 `None`。
    pub task_id: Option<String>,
    pub bridge: crate::BridgeClient,
    pub(crate) running: bool,
    pub(crate) cancellation: Option<watch::Receiver<bool>>,
}

impl TaskContext {
    /// 取消是一个请求，不代表临时产物已清除或业务尚未提交。
    pub fn is_cancellation_requested(&self) -> bool {
        self.cancellation
            .as_ref()
            .is_some_and(|signal| *signal.borrow())
    }

    /// 等待显式取消请求；未协商或非协作动作不会被唤醒。
    pub async fn cancelled(&self) {
        if let Some(mut signal) = self.cancellation.clone()
            && signal.wait_for(|requested| *requested).await.is_ok()
        {
            return;
        }
        std::future::pending::<()>().await;
    }

    /// 已收到请求、确认没有发布并已完成清理后，返回此错误作为动作回执。
    /// 不能确认是否提交时应报告 OutcomeUnknown，不得用本方法代替核对。
    pub fn complete_cancelled(&self) -> crate::CallError {
        if self.is_cancellation_requested() {
            crate::CallError {
                code: crate::CallCode::Cancelled,
                message: String::new(),
            }
        } else {
            crate::CallError {
                code: crate::CallCode::OutcomeUnknown,
                message: "没有收到可确认的任务取消请求".into(),
            }
        }
    }

    pub fn is_running_task(&self) -> bool {
        self.running
    }

    /// 插件单元测试专用：返回一个已领取任务上下文与协作取消开关，模拟宿主
    /// 为声明协作取消的动作派发任务后的取消信号通路。真实信号只来自宿主
    /// IPC，业务代码不得使用本方法。
    #[doc(hidden)]
    pub fn cancellation_signal_for_test() -> (Self, watch::Sender<bool>) {
        let (sender, receiver) = watch::channel(false);
        let (tasks, _) = TaskClient::channel();
        (
            Self {
                tasks,
                task_id: Some("test".into()),
                bridge: crate::BridgeClient::new(false),
                running: true,
                cancellation: Some(receiver),
            },
            sender,
        )
    }
}

/// 任务信号仅允许当前连接上正在执行且身份完全匹配的调用接收。
#[derive(Default)]
pub(crate) struct Cancellations(HashMap<u64, (String, u64, watch::Sender<bool>)>);

impl Cancellations {
    pub(crate) fn register(
        &mut self,
        sequence: u64,
        task_id: String,
        generation: u64,
    ) -> anyhow::Result<watch::Receiver<bool>> {
        let std::collections::hash_map::Entry::Vacant(entry) = self.0.entry(sequence) else {
            anyhow::bail!("协作任务调用序号重复");
        };
        let (sender, receiver) = watch::channel(false);
        entry.insert((task_id, generation, sender));
        Ok(receiver)
    }

    pub(crate) fn request(&self, sequence: u64, task_id: &str, generation: u64) {
        if let Some((id, expected, signal)) = self.0.get(&sequence)
            && id == task_id
            && *expected == generation
        {
            signal.send_if_modified(|requested| !std::mem::replace(requested, true));
        }
    }

    pub(crate) fn remove(&mut self, sequence: u64) {
        self.0.remove(&sequence);
    }
}

impl TaskClient {
    pub(crate) fn with_progress(
        mut self,
        sender: mpsc::Sender<WorkerFrame>,
        task_id: String,
    ) -> Self {
        self.progress = Some((sender, task_id));
        self
    }

    /// 尽力汇报非持久进度；队列繁忙时合并为跳过本样本，不阻塞业务。
    pub async fn report_progress(
        &self,
        task_id: impl Into<String>,
        progress: TaskProgress,
    ) -> Result<(), TaskError> {
        let task_id = task_id.into();
        let (sender, owner) = self.progress.as_ref().ok_or_else(|| TaskError {
            code: TaskErrorCode::FailedPrecondition,
            message: "任务进度协议未协商或当前调用不拥有任务".into(),
        })?;
        if owner != &task_id || !progress.is_valid() {
            return Err(TaskError {
                code: TaskErrorCode::InvalidArgument,
                message: "任务进度格式或所属任务不匹配".into(),
            });
        }
        match sender.try_send(WorkerFrame::TaskProgress { task_id, progress }) {
            Ok(()) | Err(mpsc::error::TrySendError::Full(_)) => Ok(()),
            Err(mpsc::error::TrySendError::Closed(_)) => Err(disconnected()),
        }
    }
    pub(crate) fn channel() -> (Self, mpsc::Receiver<Command>) {
        let (sender, receiver) = mpsc::channel(MAX_ACTIVE_CALLS);
        (
            Self {
                sender,
                progress: None,
            },
            receiver,
        )
    }

    /// 持久入队并返回快照，不等待任务执行完成。
    pub async fn submit(
        &self,
        action: impl Into<String>,
        request_id: impl Into<String>,
        input: Object,
    ) -> Result<TaskSnapshot, TaskError> {
        self.request(TaskRequest::Submit {
            action: action.into(),
            request_id: request_id.into(),
            input,
        })
        .await
    }

    pub async fn get(&self, task_id: impl Into<String>) -> Result<TaskSnapshot, TaskError> {
        self.request(TaskRequest::Get {
            task_id: task_id.into(),
        })
        .await
    }

    /// 请求取消排队或支持协作取消的运行中任务；放弃等待此方法的回复本身不会撤销已发送的请求。
    pub async fn cancel(&self, task_id: impl Into<String>) -> Result<TaskSnapshot, TaskError> {
        self.request(TaskRequest::Cancel {
            task_id: task_id.into(),
        })
        .await
    }

    async fn request(&self, request: TaskRequest) -> Reply {
        let (reply, result) = oneshot::channel();
        self.sender
            .try_send(Command { request, reply })
            .map_err(|error| match error {
                mpsc::error::TrySendError::Full(_) => limit_error(),
                mpsc::error::TrySendError::Closed(_) => disconnected(),
            })?;
        result.await.map_err(|_| disconnected())?
    }
}

fn disconnected() -> TaskError {
    TaskError {
        code: TaskErrorCode::Unavailable,
        message: "宿主任务通道已关闭；已发送请求的结果可能未知".into(),
    }
}

fn limit_error() -> TaskError {
    TaskError {
        code: TaskErrorCode::ResourceExhausted,
        message: "Worker 待处理任务请求已达上限".into(),
    }
}

pub(crate) struct Command {
    request: TaskRequest,
    reply: oneshot::Sender<Reply>,
}

#[derive(Default)]
pub(crate) struct Pending {
    last_sequence: u64,
    replies: HashMap<u64, oneshot::Sender<Reply>>,
}

impl Pending {
    pub(crate) fn prepare(&mut self, command: Command) -> Option<EncodedFrame> {
        if command.reply.is_closed() {
            return None;
        }
        // 即使调用者放弃等待，已发送的请求仍占一个名额，直到宿主回执。
        if self.replies.len() >= MAX_ACTIVE_CALLS {
            let _ = command.reply.send(Err(limit_error()));
            return None;
        }
        // 序号不可复用，迟到回执不能完成另一个请求。
        let Some(sequence) = self.last_sequence.checked_add(1) else {
            let _ = command.reply.send(Err(limit_error()));
            return None;
        };
        self.last_sequence = sequence;
        match EncodedFrame::new(&WorkerFrame::TaskRequest {
            sequence,
            request: command.request,
        }) {
            Ok(frame) => {
                self.replies.insert(sequence, command.reply);
                Some(frame)
            }
            Err(_) => {
                let _ = command.reply.send(Err(TaskError {
                    code: TaskErrorCode::ResourceExhausted,
                    message: "任务请求超出 IPC 帧大小上限，未发送".into(),
                }));
                None
            }
        }
    }

    pub(crate) fn resolve(&mut self, sequence: u64, result: Reply) {
        if let Some(reply) = self.replies.remove(&sequence) {
            let _ = reply.send(result);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn replies_are_bounded_and_disconnect_releases_waiters() {
        let (client, mut requests) = TaskClient::channel();
        let mut pending = Pending::default();
        let mut waiters = Vec::new();
        for _ in 0..MAX_ACTIVE_CALLS {
            let client = client.clone();
            waiters.push(tokio::spawn(async move { client.get("t").await }));
            assert!(pending.prepare(requests.recv().await.unwrap()).is_some());
        }
        let other = client.clone();
        let excess = tokio::spawn(async move { other.get("t").await });
        assert!(pending.prepare(requests.recv().await.unwrap()).is_none());
        assert_eq!(
            excess.await.unwrap().unwrap_err().code,
            TaskErrorCode::ResourceExhausted
        );
        drop(requests);
        drop(pending);
        for waiter in waiters {
            assert_eq!(
                waiter.await.unwrap().unwrap_err().code,
                TaskErrorCode::Unavailable
            );
        }
        assert_eq!(
            client.get("t").await.unwrap_err().code,
            TaskErrorCode::Unavailable
        );
    }
}
