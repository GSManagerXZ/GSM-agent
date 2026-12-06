mod files;
mod http;
mod model;
mod websocket;

pub use files::{DownloadEvent, DownloadStream};
use gsm_plugin_sdk::{
    BridgeCapability, BridgeClient, BridgeStream, Object, TaskClient, TaskContext, TaskProgress,
};
pub use http::{HttpBody, HttpRequestBody, HttpResponseReader};
pub use model::{
    DownloadOptions, Field, Multipart, NetworkError, Protocol, RequestOptions, Response,
    ResponseHead, TransferResult, UploadMethod, UploadOptions,
};
pub use websocket::{WebSocket, WebSocketMessage, WebSocketReceiver, WebSocketSender};

pub const PROVIDER_ID: &str = "network.egress";
pub const CONTRACT: &str = "gsm.network";
pub const CONTRACT_VERSION: u32 = 1;

pub fn import() -> BridgeCapability {
    BridgeCapability {
        provider_id: PROVIDER_ID.into(),
        contract: CONTRACT.into(),
        version: CONTRACT_VERSION,
        operations: ["request", "download", "upload", "websocket"]
            .map(str::to_owned)
            .into(),
    }
}

/// 每次调用都使用本次宿主处理器的上下文，不跨任务缓存任务凭据。
pub struct NetworkClient {
    bridge: BridgeClient,
    task: Option<(TaskClient, String)>,
}

impl NetworkClient {
    pub fn new(context: &TaskContext) -> Self {
        let task = if context.is_running_task() {
            context
                .task_id
                .clone()
                .map(|id| (context.tasks.clone(), id))
        } else {
            None
        };
        Self {
            bridge: context.bridge.clone(),
            task,
        }
    }

    fn require_task(&self) -> Result<(), NetworkError> {
        if self.task.is_some() {
            Ok(())
        } else {
            Err(NetworkError::TaskRequired)
        }
    }

    async fn open(&self, operation: &str, params: Object) -> Result<BridgeStream, NetworkError> {
        self.bridge
            .open(PROVIDER_ID, CONTRACT, CONTRACT_VERSION, operation, params)
            .await
            .map_err(Into::into)
    }

    async fn report(&self, progress: &TaskProgress) -> Result<(), NetworkError> {
        let (tasks, task_id) = self.task.as_ref().ok_or(NetworkError::TaskRequired)?;
        tasks
            .report_progress(task_id.clone(), progress.clone())
            .await
            .map_err(|error| NetworkError::Progress(error.to_string()))?;
        Ok(())
    }
}
