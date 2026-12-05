use crate::{EncodedFrame, MAX_ACTIVE_CALLS, Object, WorkerFrame};
use serde::{Deserialize, Serialize};
use std::{collections::HashMap, fmt};
use tokio::sync::{mpsc, oneshot};

pub const TASK_PROTOCOL: u32 = 1;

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
}

/// 任务入口的同步和异步处理器都能访问此上下文。
#[derive(Clone, Debug)]
pub struct TaskContext {
    pub tasks: TaskClient,
    /// 仅宿主执行已领取任务时有值；普通调用为 `None`。
    pub task_id: Option<String>,
}

impl TaskClient {
    pub(crate) fn channel() -> (Self, mpsc::Receiver<Command>) {
        let (sender, receiver) = mpsc::channel(MAX_ACTIVE_CALLS);
        (Self { sender }, receiver)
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

    /// 请求取消排队任务；放弃等待此方法的回复本身不会撤销已发送的请求。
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
