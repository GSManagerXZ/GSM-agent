//! `file.manager.fs` v1 调用端。长操作只能使用正在运行的框架任务上下文。

mod transfer;
pub mod wire;

use gsm_plugin_sdk::{
    BridgeCapability, BridgeClient, BridgeError, BridgeMessage, BridgeStream, Object, TaskContext,
};
use serde::{Serialize, de::DeserializeOwned};
use serde_json::Value;
pub use transfer::{FileReader, FileWriter};
use wire::{
    Cancel, CopyParams, Generation, ListParams, MoveParams, PageTail, PathParams, ReadParams,
    RemoveTreeParams, WriteParams,
};
pub use wire::{Entry, EntryKind, Page, WriteDisposition};

pub const PROVIDER_ID: &str = "file.manager";
pub const CONTRACT: &str = "file.manager.fs";
pub const CONTRACT_VERSION: u32 = 1;
pub const OPERATIONS: [&str; 10] = [
    "list",
    "stat",
    "createDir",
    "move",
    "delete",
    "generation",
    "copy",
    "removeTree",
    "read",
    "write",
];

pub fn import() -> BridgeCapability {
    BridgeCapability {
        provider_id: PROVIDER_ID.into(),
        contract: CONTRACT.into(),
        version: CONTRACT_VERSION,
        operations: OPERATIONS.map(str::to_owned).into(),
    }
}

#[derive(Clone, Debug)]
pub struct FileClient {
    bridge: BridgeClient,
    task: Option<TaskContext>,
}

impl FileClient {
    /// 使用当前调用的 Bridge，仅允许短操作，不跨调用缓存。
    pub fn new(bridge: BridgeClient) -> Self {
        Self { bridge, task: None }
    }

    /// 只能从宿主正在执行的持久任务中获取长操作客户端。
    pub fn for_task(context: &TaskContext) -> Result<Self, BridgeError> {
        if !context.is_running_task() {
            return Err(task_required());
        }
        Ok(Self {
            bridge: context.bridge.clone(),
            task: Some(context.clone()),
        })
    }

    pub async fn list(
        &self,
        path: &str,
        limit: u32,
        cursor: Option<&str>,
    ) -> Result<Page, BridgeError> {
        let mut stream = self
            .open(
                "list",
                ListParams {
                    path: path.into(),
                    limit,
                    cursor: cursor.map(str::to_owned),
                },
            )
            .await?;
        let mut entries = Vec::new();
        let tail = loop {
            let value = event(&mut stream).await?;
            match (value.contains_key("name"), value.contains_key("generation")) {
                (true, false) => {
                    if entries.len() >= limit.min(wire::MAX_PAGE_ENTRIES) as usize {
                        return Err(protocol("目录页返回的条目超过请求上限"));
                    }
                    entries.push(decode(value)?);
                }
                (false, true) => break decode::<PageTail>(value)?,
                _ => return Err(protocol("目录页事件既不是条目，也不是分页尾部")),
            }
        };
        finish(&mut stream).await?;
        Ok(Page {
            entries,
            generation: tail.generation,
            next_cursor: tail.next_cursor,
        })
    }

    pub async fn stat(&self, path: &str) -> Result<Entry, BridgeError> {
        let mut stream = self.open("stat", path_params(path)).await?;
        reply(&mut stream).await
    }

    pub async fn create_dir(&self, path: &str) -> Result<(), BridgeError> {
        self.mutate("createDir", path_params(path)).await
    }

    pub async fn move_path(&self, source: &str, target: &str) -> Result<(), BridgeError> {
        self.mutate(
            "move",
            MoveParams {
                source: source.into(),
                target: target.into(),
            },
        )
        .await
    }

    pub async fn delete(&self, path: &str) -> Result<(), BridgeError> {
        self.mutate("delete", path_params(path)).await
    }

    pub async fn generation(&self) -> Result<String, BridgeError> {
        let mut stream = self.open("generation", Object::new()).await?;
        let info: Generation = reply(&mut stream).await?;
        Ok(info.generation)
    }

    pub async fn copy(
        &self,
        source: &str,
        target: &str,
        generation: &str,
    ) -> Result<(), BridgeError> {
        self.batch(
            "copy",
            CopyParams {
                source: source.into(),
                target: target.into(),
                generation: generation.into(),
            },
        )
        .await
    }

    pub async fn remove_tree(
        &self,
        path: &str,
        identity: &str,
        generation: &str,
    ) -> Result<(), BridgeError> {
        self.batch(
            "removeTree",
            RemoveTreeParams {
                path: path.into(),
                identity: identity.into(),
                generation: generation.into(),
            },
        )
        .await
    }

    pub async fn read(&self, path: &str, generation: &str) -> Result<FileReader, BridgeError> {
        self.require_task()?;
        let stream = self
            .open(
                "read",
                ReadParams {
                    path: path.into(),
                    generation: generation.into(),
                },
            )
            .await?;
        FileReader::start(stream).await
    }

    /// 等待提供方确认暂存已就绪；调用方应显式提交或中止。
    pub async fn write(
        &self,
        path: &str,
        generation: &str,
        disposition: WriteDisposition,
    ) -> Result<FileWriter, BridgeError> {
        self.require_task()?;
        let stream = self
            .open(
                "write",
                WriteParams {
                    path: path.into(),
                    generation: generation.into(),
                    disposition,
                },
            )
            .await?;
        FileWriter::start(stream).await
    }

    fn require_task(&self) -> Result<&TaskContext, BridgeError> {
        self.task.as_ref().ok_or_else(task_required)
    }

    async fn open(
        &self,
        operation: &str,
        params: impl Serialize,
    ) -> Result<BridgeStream, BridgeError> {
        self.bridge
            .open(
                PROVIDER_ID,
                CONTRACT,
                CONTRACT_VERSION,
                operation,
                encode(params)?,
            )
            .await
    }

    async fn mutate(&self, operation: &str, params: impl Serialize) -> Result<(), BridgeError> {
        let mut stream = self.open(operation, params).await?;
        finish(&mut stream).await.map_err(uncertain_if_unavailable)
    }

    async fn batch(&self, operation: &str, params: impl Serialize) -> Result<(), BridgeError> {
        let task = self.require_task()?;
        if task.is_cancellation_requested() {
            return Err(BridgeError::new(
                "cancelled",
                "任务已请求取消，未启动文件操作",
            ));
        }
        let cancel = encode(Cancel { cancel: true })?;
        let mut stream = self.open(operation, params).await?;
        let result = tokio::select! {
            biased;
            result = finish(&mut stream) => result,
            () = task.cancelled() => {
                // 发送失败可能是终态先入队；仍等待并优先使用真实回执。
                let _ = stream.send_event(cancel).await;
                finish(&mut stream).await
            }
        };
        result.map_err(uncertain_if_unavailable)
    }
}

fn path_params(path: &str) -> PathParams {
    PathParams { path: path.into() }
}

fn task_required() -> BridgeError {
    BridgeError::new(
        "invalidArgument",
        "长文件操作必须在正在执行的框架任务中调用",
    )
}

fn protocol(message: &str) -> BridgeError {
    BridgeError::new("invalidResponse", message)
}

fn uncertain_if_unavailable(error: BridgeError) -> BridgeError {
    if error.code == "unavailable" {
        BridgeError::new(
            "outcomeUnknown",
            format!("文件操作可能已执行，但未收到明确回执：{}", error.message),
        )
    } else {
        error
    }
}

fn encode(params: impl Serialize) -> Result<Object, BridgeError> {
    match serde_json::to_value(params) {
        Ok(Value::Object(params)) => Ok(params),
        _ => Err(BridgeError::new(
            "invalidArgument",
            "文件操作参数无法编码为对象",
        )),
    }
}

fn decode<T: DeserializeOwned>(value: Object) -> Result<T, BridgeError> {
    serde_json::from_value(Value::Object(value))
        .map_err(|error| protocol(&format!("文件操作回执字段无效：{error}")))
}

async fn event(stream: &mut BridgeStream) -> Result<Object, BridgeError> {
    match stream.recv().await? {
        Some(BridgeMessage::Event(value)) => Ok(value),
        _ => Err(protocol("文件操作未返回所需的事件")),
    }
}

async fn finish(stream: &mut BridgeStream) -> Result<(), BridgeError> {
    match stream.recv().await? {
        None => Ok(()),
        Some(_) => Err(protocol("文件操作未按约定返回终态")),
    }
}

async fn reply<T: DeserializeOwned>(stream: &mut BridgeStream) -> Result<T, BridgeError> {
    let value = event(stream).await?;
    finish(stream).await?;
    decode(value)
}

#[cfg(test)]
mod tests;
