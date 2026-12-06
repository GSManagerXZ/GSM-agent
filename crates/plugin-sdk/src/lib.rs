use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Map, Value};
use std::future::Future;
use std::sync::Arc;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::task::JoinSet;

mod bridge;
mod config;
pub mod file_transfer;
pub use bridge::{
    BRIDGE_CREDIT, BRIDGE_PROTOCOL, BridgeCapability, BridgeClient, BridgeError, BridgeMessage,
    BridgePacket, BridgeReceiver, BridgeSender, BridgeSide, BridgeStream, MAX_BRIDGE_DATA,
    MAX_BRIDGE_STREAMS, bridge_object_fits,
};
mod reload;
pub mod resource;
mod stream;
mod task;
pub use config::{CONFIG_PATH_ENV, MAX_CONFIG_BYTES, PluginConfig};
pub use reload::RELOAD_PROTOCOL;
use reload::ReloadHook;
pub use stream::{
    MAX_STREAM_PAYLOAD, MAX_STREAMS, STREAM_PROTOCOL, StreamCode, StreamError, StreamMethod,
    StreamOutput, StreamPeer,
};
pub use task::{
    TASK_CANCEL_PROTOCOL, TASK_PROGRESS_PROTOCOL, TASK_PROTOCOL, TaskClient, TaskContext,
    TaskError, TaskErrorCode, TaskProgress, TaskRequest, TaskSnapshot, TaskState,
};

pub const IPC_MAJOR: u32 = 1;
pub const MAX_FRAME: usize = 4 * 1024 * 1024;
pub const MAX_ACTIVE_CALLS: usize = 64;
pub type Object = Map<String, Value>;

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Action {
    pub name: String,
    pub input_schema: Object,
    pub output_schema: Object,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(
    tag = "type",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum HostFrame {
    Hello {
        ipc_major: u32,
        #[serde(default, skip_serializing_if = "is_zero")]
        task_protocol: u32,
        #[serde(default, skip_serializing_if = "is_zero")]
        stream_protocol: u32,
        #[serde(default, skip_serializing_if = "is_zero")]
        reload_protocol: u32,
        #[serde(default, skip_serializing_if = "is_zero")]
        bridge_protocol: u32,
        #[serde(default, skip_serializing_if = "is_zero")]
        task_progress_protocol: u32,
        #[serde(default, skip_serializing_if = "is_zero")]
        task_cancel_protocol: u32,
    },
    BridgeIncoming {
        stream_id: u64,
        operation: String,
        params: Object,
    },
    BridgePacket {
        stream_id: u64,
        side: BridgeSide,
        packet: BridgePacket,
    },
    Reload {
        sequence: u64,
    },
    Call {
        sequence: u64,
        request_id: String,
        action: String,
        input: Object,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        task_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        task_generation: Option<u64>,
    },
    TaskCancel {
        sequence: u64,
        task_id: String,
        generation: u64,
    },
    TaskReply {
        sequence: u64,
        result: std::result::Result<TaskSnapshot, TaskError>,
    },
    StreamOpen {
        stream_id: u64,
        method: StreamMethod,
        payload: Vec<u8>,
    },
    StreamInput {
        stream_id: u64,
        payload: Vec<u8>,
    },
    StreamPoll {
        stream_id: u64,
    },
    StreamCancel {
        stream_id: u64,
    },
    Shutdown,
}

fn is_zero(value: &u32) -> bool {
    *value == 0
}

fn is_false(value: &bool) -> bool {
    !*value
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(
    tag = "type",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum WorkerFrame {
    Ready {
        ipc_major: u32,
        plugin_id: String,
        version: String,
        actions: Vec<Action>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        async_actions: Vec<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        streaming_methods: Vec<StreamMethod>,
        #[serde(default, skip_serializing_if = "is_zero")]
        reload_protocol: u32,
        #[serde(default, skip_serializing_if = "is_false")]
        has_config: bool,
        #[serde(default, skip_serializing_if = "is_zero")]
        bridge_protocol: u32,
        #[serde(default, skip_serializing_if = "is_zero")]
        task_progress_protocol: u32,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        cooperative_actions: Vec<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        imports: Vec<BridgeCapability>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        exports: Vec<BridgeCapability>,
    },
    BridgeOpen {
        stream_id: u64,
        provider_id: String,
        contract: String,
        version: u32,
        operation: String,
        params: Object,
    },
    BridgePacket {
        stream_id: u64,
        side: BridgeSide,
        packet: BridgePacket,
    },
    TaskProgress {
        task_id: String,
        progress: TaskProgress,
    },
    Reloaded {
        sequence: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
    StreamEvent {
        stream_id: u64,
        payload: Vec<u8>,
    },
    StreamClosed {
        stream_id: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<StreamError>,
    },
    TaskRequest {
        sequence: u64,
        request: TaskRequest,
    },
    Result {
        sequence: u64,
        request_id: String,
        output: Object,
    },
    Error {
        sequence: u64,
        request_id: String,
        code: CallCode,
        message: String,
    },
    // 只在钩子失败时发送；旧宿主仍会观测到启动或退出失败。
    StartupFailed {
        message: String,
    },
    ShutdownFailed {
        message: String,
    },
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CallCode {
    InvalidArgument,
    NotFound,
    ResourceExhausted,
    Internal,
    /// 执行方暂不可用，不能从此错误推断目标不存在。
    Unavailable,
    /// 有副作用的操作已派发，但执行结果未得到确认；不能盲目重试。
    OutcomeUnknown,
    /// 已收到任务取消请求并确认安全收尾；普通调用不可使用。
    Cancelled,
}

pub struct CallError {
    pub code: CallCode,
    pub message: String,
}

impl CallError {
    pub fn invalid(message: impl Into<String>) -> Self {
        Self {
            code: CallCode::InvalidArgument,
            message: message.into(),
        }
    }

    pub fn unknown_action() -> Self {
        Self {
            code: CallCode::NotFound,
            message: "action not found".into(),
        }
    }
}

pub struct Call {
    pub request_id: String,
    pub action: String,
    pub input: Object,
}

pub async fn read_frame<R: AsyncRead + Unpin, T: DeserializeOwned>(
    reader: &mut R,
) -> Result<Option<T>> {
    let mut header = [0; 4];
    if reader.read(&mut header[..1]).await? == 0 {
        return Ok(None);
    }
    reader
        .read_exact(&mut header[1..])
        .await
        .context("truncated frame header")?;
    let length = u32::from_be_bytes(header) as usize;
    if !(1..=MAX_FRAME).contains(&length) {
        bail!("IPC frame length outside bounds");
    }
    let mut body = vec![0; length];
    reader
        .read_exact(&mut body)
        .await
        .context("truncated frame body")?;
    serde_json::from_slice(&body)
        .context("invalid IPC frame JSON")
        .map(Some)
}

pub struct EncodedFrame(Vec<u8>);

impl EncodedFrame {
    pub fn new(frame: &impl Serialize) -> Result<Self> {
        let body = serde_json::to_vec(frame)?;
        if body.len() > MAX_FRAME {
            bail!("IPC frame exceeds maximum length");
        }
        Ok(Self(body))
    }

    pub async fn write(&self, writer: &mut (impl AsyncWrite + Unpin)) -> Result<()> {
        writer
            .write_all(&(self.0.len() as u32).to_be_bytes())
            .await?;
        writer.write_all(&self.0).await?;
        writer.flush().await?;
        Ok(())
    }
}

pub async fn write_frame<W: AsyncWrite + Unpin, T: Serialize>(
    writer: &mut W,
    frame: &T,
) -> Result<()> {
    EncodedFrame::new(frame)?.write(writer).await
}

pub async fn serve<F, Fut>(
    plugin_id: &str,
    version: &str,
    actions: Vec<Action>,
    handler: F,
) -> Result<()>
where
    F: Fn(Call) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = std::result::Result<Object, CallError>> + Send + 'static,
{
    serve_with_hooks(plugin_id, version, actions, handler, Hooks::default()).await
}

type HookFuture = std::pin::Pin<Box<dyn Future<Output = Result<()>> + Send>>;
type Hook = Box<dyn FnOnce() -> HookFuture + Send>;

/// 同一 Worker 代次的可选异步生命周期钩子。普通动作处理器可以通过 `Arc` 与钩子共享代次资源。
#[derive(Default)]
pub struct Hooks {
    start: Option<Hook>,
    stop: Option<Hook>,
    reload: Option<ReloadHook>,
    config: Option<config::ConfigSetup>,
    bridge: Option<bridge::Extension>,
    cooperative_actions: Vec<String>,
}

impl Hooks {
    /// 声明支持协作取消的异步动作；宿主未协商时仍可执行，但不能请求运行中取消。
    pub fn with_cooperative_task_cancellation<I, S>(mut self, actions: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.cooperative_actions = actions.into_iter().map(Into::into).collect();
        self
    }

    pub fn with_bridge_imports(mut self, imports: Vec<BridgeCapability>) -> Self {
        self.bridge
            .get_or_insert_with(|| bridge::Extension {
                imports: vec![],
                exports: vec![],
                handler: None,
            })
            .imports = imports;
        self
    }

    pub fn with_bridge_exports<F, Fut>(mut self, exports: Vec<BridgeCapability>, handler: F) -> Self
    where
        F: Fn(String, Object, BridgeStream) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<(), BridgeError>> + Send + 'static,
    {
        let extension = self.bridge.get_or_insert_with(|| bridge::Extension {
            imports: vec![],
            exports: vec![],
            handler: None,
        });
        extension.exports = exports;
        extension.handler = Some(Arc::new(move |operation, params, stream| {
            Box::pin(handler(operation, params, stream))
        }));
        self
    }
    /// 有效 Hello 后、Ready 前运行一次。返回错误时不会发布能力；部分初始化由插件自行回滚。
    pub fn on_start<F, Fut>(mut self, hook: F) -> Self
    where
        F: FnOnce() -> Fut + Send + 'static,
        Fut: Future<Output = Result<()>> + Send + 'static,
    {
        self.start = Some(Box::new(move || Box::pin(hook())));
        self
    }

    /// 协商成功后可多次串行运行。钩子必须异步让出执行权、可取消，不得脱离框架启动后台工作。
    /// 三秒内未完成则拒绝；插件要避免在成功前切换外部资源。
    pub fn on_reload<F, Fut>(mut self, hook: F) -> Self
    where
        F: Fn() -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<()>> + Send + 'static,
    {
        self.reload = Some(Arc::new(move || {
            let future = hook();
            Box::pin(async move {
                future
                    .await
                    .map_err(|_| anyhow::anyhow!("插件重载钩子失败"))?;
                Ok(None)
            })
        }));
        self
    }

    /// 收到正常 Shutdown 后运行一次。IPC 突然断开或宿主强停时不保证运行。
    pub fn on_stop<F, Fut>(mut self, hook: F) -> Self
    where
        F: FnOnce() -> Fut + Send + 'static,
        Fut: Future<Output = Result<()>> + Send + 'static,
    {
        self.stop = Some(Box::new(move || Box::pin(hook())));
        self
    }
}

pub async fn serve_with_hooks<F, Fut>(
    plugin_id: &str,
    version: &str,
    actions: Vec<Action>,
    handler: F,
    hooks: Hooks,
) -> Result<()>
where
    F: Fn(Call) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = std::result::Result<Object, CallError>> + Send + 'static,
{
    serve_stdio(
        plugin_id,
        version,
        actions,
        None,
        None,
        move |call, _| handler(call),
        hooks,
    )
    .await
}

/// 注册全部动作及其中必须通过宿主任务执行的动作名。
/// 两类动作共享处理器；`TaskContext::task_id` 区分任务派发与普通调用。
/// 此入口即使不声明异步动作也需要宿主任务协议，因为同步动作也可以使用任务客户端。
pub async fn serve_with_tasks<F, Fut>(
    plugin_id: &str,
    version: &str,
    actions: Vec<Action>,
    async_actions: Vec<String>,
    handler: F,
    hooks: Hooks,
) -> Result<()>
where
    F: Fn(Call, TaskContext) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = std::result::Result<Object, CallError>> + Send + 'static,
{
    serve_stdio(
        plugin_id,
        version,
        actions,
        Some(async_actions),
        None,
        handler,
        hooks,
    )
    .await
}

/// 注册任务动作和可流式调用的方法。非空方法列表要求宿主支持 `STREAM_PROTOCOL`。
/// 同一 IPC 连接的 Open ID 必须非零且严格递增；未打开或已关闭流的其他帧不会排队。
/// 输出初始没有额度，每次 Poll 只允许一个事件；终态不占额度。
/// 宿主须持续读取共享 IPC 并分流。SDK 不等待插件消费输入，队列满则仅关闭对应流。
/// 正常退出和 IPC 错误都回收 SDK 管理的流处理器；不要将订阅移入脱离处理器的后台任务。
#[allow(clippy::too_many_arguments)]
pub async fn serve_with_streams<F, Fut, S, SFut>(
    plugin_id: &str,
    version: &str,
    actions: Vec<Action>,
    async_actions: Vec<String>,
    streaming_methods: Vec<StreamMethod>,
    handler: F,
    on_stream: S,
    hooks: Hooks,
) -> Result<()>
where
    F: Fn(Call, TaskContext) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = std::result::Result<Object, CallError>> + Send + 'static,
    S: Fn(StreamMethod, Vec<u8>, StreamPeer) -> SFut + Send + Sync + 'static,
    SFut: Future<Output = std::result::Result<(), StreamError>> + Send + 'static,
{
    serve_stdio(
        plugin_id,
        version,
        actions,
        Some(async_actions),
        Some(stream::Extension::new(streaming_methods, on_stream)),
        handler,
        hooks,
    )
    .await
}

async fn serve_stdio<F, Fut>(
    plugin_id: &str,
    version: &str,
    actions: Vec<Action>,
    task_actions: Option<Vec<String>>,
    stream_extension: Option<stream::Extension>,
    handler: F,
    hooks: Hooks,
) -> Result<()>
where
    F: Fn(Call, TaskContext) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = std::result::Result<Object, CallError>> + Send + 'static,
{
    // 专用线程不依赖 Tokio 的 stdin 阻塞任务结束；宿主断开时控制通道自然关闭。
    let (incoming, receiver) = tokio::sync::mpsc::channel(MAX_ACTIVE_CALLS);
    std::thread::spawn(move || read_stdin(incoming));
    serve_frames(
        receiver,
        tokio::io::stdout(),
        plugin_id,
        version,
        actions,
        task_actions,
        stream_extension,
        handler,
        hooks,
    )
    .await
}

fn read_stdin(sender: tokio::sync::mpsc::Sender<Result<HostFrame>>) {
    use std::io::Read;
    let mut reader = std::io::stdin().lock();
    loop {
        let next = (|| -> Result<Option<HostFrame>> {
            let mut header = [0; 4];
            if reader.read(&mut header[..1])? == 0 {
                return Ok(None);
            }
            reader.read_exact(&mut header[1..])?;
            let length = u32::from_be_bytes(header) as usize;
            if !(1..=MAX_FRAME).contains(&length) {
                bail!("IPC frame length outside bounds");
            }
            let mut body = vec![0; length];
            reader.read_exact(&mut body)?;
            Ok(Some(serde_json::from_slice(&body)?))
        })();
        let frame = match next {
            Ok(Some(frame)) => Ok(frame),
            Ok(None) => return,
            Err(error) => {
                let _ = sender.blocking_send(Err(error));
                return;
            }
        };
        if sender.blocking_send(frame).is_err() {
            return;
        }
    }
}

async fn serve_frames<W, F, Fut>(
    mut reader: tokio::sync::mpsc::Receiver<Result<HostFrame>>,
    mut writer: W,
    plugin_id: &str,
    version: &str,
    actions: Vec<Action>,
    task_actions: Option<Vec<String>>,
    stream_extension: Option<stream::Extension>,
    handler: F,
    hooks: Hooks,
) -> Result<()>
where
    W: AsyncWrite + Unpin,
    F: Fn(Call, TaskContext) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = std::result::Result<Object, CallError>> + Send + 'static,
{
    let (
        task_protocol,
        stream_protocol,
        host_reload_protocol,
        host_bridge,
        host_progress,
        host_cancel,
    ) = match reader.recv().await.transpose()? {
        Some(HostFrame::Hello {
            ipc_major: IPC_MAJOR,
            task_protocol,
            stream_protocol,
            reload_protocol,
            bridge_protocol,
            task_progress_protocol,
            task_cancel_protocol,
        }) => (
            task_protocol,
            stream_protocol,
            reload_protocol,
            bridge_protocol,
            task_progress_protocol,
            task_cancel_protocol,
        ),
        _ => bail!("missing or incompatible host hello"),
    };
    let tasks_enabled = task_actions.is_some();
    let async_actions = task_actions.unwrap_or_default();
    let incompatibility = if tasks_enabled && task_protocol != TASK_PROTOCOL {
        Some(format!(
            "宿主任务协议不兼容：需要版本 {TASK_PROTOCOL}，实际版本 {task_protocol}（0 表示未声明）"
        ))
    } else {
        let mut seen = std::collections::HashSet::new();
        async_actions.iter().find_map(|name| {
            if !actions.iter().any(|action| action.name == *name) {
                Some(format!("异步动作未注册：{name}"))
            } else if !seen.insert(name) {
                Some(format!("重复声明异步动作：{name}"))
            } else {
                None
            }
        })
    };
    let mut cooperative_actions = hooks.cooperative_actions;
    let incompatibility = incompatibility.or_else(|| {
        let mut seen = std::collections::HashSet::new();
        cooperative_actions.iter().find_map(|name| {
            (!async_actions.contains(name) || !seen.insert(name))
                .then(|| format!("协作取消动作必须是不重复的异步动作：{name}"))
        })
    });
    if host_cancel != TASK_CANCEL_PROTOCOL {
        cooperative_actions.clear();
    }
    let streaming_methods = stream_extension
        .as_ref()
        .map(|extension| extension.methods.clone())
        .unwrap_or_default();
    let incompatibility = incompatibility.or_else(|| {
        if !streaming_methods.is_empty() && stream_protocol != STREAM_PROTOCOL {
            Some(format!(
                "宿主流协议不兼容：需要版本 {STREAM_PROTOCOL}，实际版本 {stream_protocol}（0 表示未声明）"
            ))
        } else if streaming_methods
            .iter()
            .enumerate()
            .any(|(index, method)| streaming_methods[..index].contains(method))
        {
            Some("重复声明流方法".into())
        } else {
            None
        }
    });
    if let Some(message) = incompatibility {
        let error = anyhow::Error::msg(message);
        let _ = write_frame(
            &mut writer,
            &WorkerFrame::StartupFailed {
                message: hook_error(&error),
            },
        )
        .await;
        return Err(error);
    }
    let bridge_extension = hooks.bridge.filter(|_| host_bridge == BRIDGE_PROTOCOL);
    let bridge = BridgeClient::new(bridge_extension.is_some());
    let progress_enabled = tasks_enabled && host_progress == TASK_PROGRESS_PROTOCOL;
    let (progress_sender, mut progress_reports) = tokio::sync::mpsc::channel(8);
    let mut provider_tasks = JoinSet::new();
    let has_config = hooks.config.is_some();
    let reload_hook = if let Some(config) = hooks.config {
        match config(hooks.reload).await {
            Ok(reload) => reload,
            Err(error) => {
                let _ = write_frame(
                    &mut writer,
                    &WorkerFrame::StartupFailed {
                        message: hook_error(&error),
                    },
                )
                .await;
                return Err(error);
            }
        }
    } else {
        hooks.reload
    };
    let reload_hook = reload_hook.filter(|_| host_reload_protocol == RELOAD_PROTOCOL);
    let reload_protocol = if reload_hook.is_some() {
        RELOAD_PROTOCOL
    } else {
        0
    };
    if let Some(start) = hooks.start
        && let Err(error) = start().await
    {
        let _ = write_frame(
            &mut writer,
            &WorkerFrame::StartupFailed {
                message: hook_error(&error),
            },
        )
        .await;
        return Err(error.context("plugin on_start failed"));
    }
    write_frame(
        &mut writer,
        &WorkerFrame::Ready {
            ipc_major: IPC_MAJOR,
            plugin_id: plugin_id.into(),
            version: version.into(),
            actions,
            async_actions: async_actions.clone(),
            streaming_methods,
            reload_protocol,
            has_config,
            bridge_protocol: if bridge_extension.is_some() {
                BRIDGE_PROTOCOL
            } else {
                0
            },
            task_progress_protocol: if progress_enabled {
                TASK_PROGRESS_PROTOCOL
            } else {
                0
            },
            cooperative_actions: cooperative_actions.clone(),
            imports: bridge_extension
                .as_ref()
                .map(|e| e.imports.clone())
                .unwrap_or_default(),
            exports: bridge_extension
                .as_ref()
                .map(|e| e.exports.clone())
                .unwrap_or_default(),
        },
    )
    .await?;
    let handler = Arc::new(handler);
    let (client, mut task_requests) = TaskClient::channel();
    let mut pending = task::Pending::default();
    let mut tasks = JoinSet::new();
    let mut cancellations = task::Cancellations::default();
    let (mut streams, mut stream_events) = stream::Streams::new(stream_extension);
    let mut reloads = reload::Reloads::new(reload_hook);
    let shutdown: Result<bool> = async {
        loop {
            tokio::select! {
            incoming = reader.recv() => match incoming.transpose()? {
                Some(HostFrame::Call { sequence, request_id, action, input, task_id, task_generation }) => {
                    let cooperative = cooperative_actions.contains(&action);
                    if async_actions.contains(&action) != task_id.is_some()
                        || cooperative != task_generation.is_some() || task_generation == Some(0)
                    {
                        write_frame(&mut writer, &WorkerFrame::Error {
                            sequence, request_id, code: CallCode::InvalidArgument,
                            message: "动作声明与宿主任务派发不匹配".into(),
                        }).await?;
                    } else if tasks.len() >= MAX_ACTIVE_CALLS {
                        write_frame(&mut writer, &WorkerFrame::Error {sequence, request_id, code: CallCode::ResourceExhausted, message: "worker call limit reached".into()}).await?;
                    } else {
                        let handle = handler.clone();
                        let (call_bridge, bridge_scope) = bridge.scoped();
                        let call_client = match task_id.as_ref().filter(|_| progress_enabled) {
                            Some(id) => client.clone().with_progress(progress_sender.clone(), id.clone()),
                            None => client.clone(),
                        };
                        let cancellation = match (task_id.as_ref(), task_generation) {
                            (Some(id), Some(generation)) => Some(cancellations.register(sequence, id.clone(), generation)?),
                            _ => None,
                        };
                        let context = TaskContext { tasks: call_client, running: task_id.is_some(), task_id, bridge: call_bridge, cancellation };
                        tasks.spawn(async move {
                            let _bridge_scope = bridge_scope;
                            let cancellation = context.clone();
                            let reply = match handle(Call {request_id: request_id.clone(), action, input}, context).await {
                                Ok(output) => WorkerFrame::Result {sequence, request_id, output},
                                Err(CallError {code: CallCode::Cancelled, ..}) if !cancellation.is_cancellation_requested() => WorkerFrame::Error {
                                    sequence, request_id, code: CallCode::OutcomeUnknown, message: "未收到有效的任务取消请求".into(),
                                },
                                Err(CallError {code, message}) => WorkerFrame::Error {sequence, request_id, code, message},
                            };
                            (sequence, reply)
                        });
                    }
                }
                Some(HostFrame::TaskCancel { sequence, task_id, generation }) => {
                    anyhow::ensure!(host_cancel == TASK_CANCEL_PROTOCOL, "收到未协商的任务取消帧");
                    cancellations.request(sequence, &task_id, generation);
                }
                Some(HostFrame::Reload { sequence }) => {
                    if let Some(frame) = reloads.start(sequence)? {
                        write_frame(&mut writer, &frame).await?;
                    }
                }
                Some(HostFrame::TaskReply { sequence, result }) => pending.resolve(sequence, result),
                Some(HostFrame::BridgeIncoming { stream_id, operation, params }) => {
                    let extension = bridge_extension.as_ref().context("收到未协商的桥接流")?;
                    let handler = extension.handler.as_ref().context("Worker 未声明桥接提供方")?;
                    anyhow::ensure!(extension.exports.iter().any(|cap| cap.operations.contains(&operation)) && bridge_object_fits(&params), "桥接调用超出声明");
                    let Some(stream) = bridge.incoming(stream_id)? else { continue; };
                    let handler = handler.clone();
                    let completion = bridge.clone();
                    let abort = provider_tasks.spawn(async move {
                        let result = handler(operation, params, stream).await;
                        completion.provider_finished(stream_id, result.err());
                    });
                    bridge.provider_task(stream_id, abort);
                }
                Some(HostFrame::BridgePacket { stream_id, side, packet }) => bridge.packet((side, stream_id), packet)?,
                Some(HostFrame::StreamOpen { stream_id, method, payload }) => {
                    anyhow::ensure!(stream_protocol == STREAM_PROTOCOL, "收到未协商的流帧");
                    if let Some(frame) = streams.open(stream_id, method, payload)? {
                        write_frame(&mut writer, &frame).await?;
                    }
                }
                Some(HostFrame::StreamInput { stream_id, payload }) => streams.input(stream_id, payload),
                Some(HostFrame::StreamPoll { stream_id }) => streams.poll(stream_id),
                Some(HostFrame::StreamCancel { stream_id }) => streams.close(stream_id, None),
                Some(HostFrame::Shutdown) => return Ok(true),
                None => return Ok(false),
                Some(HostFrame::Hello { .. }) => bail!("unexpected hello after ready"),
            },
            frame = bridge.next_output() => write_frame(&mut writer, &frame).await?,
            report = progress_reports.recv(), if progress_enabled => {
                if let Some(report) = report { write_frame(&mut writer, &report).await?; }
            }
            done = provider_tasks.join_next(), if !provider_tasks.is_empty() => {
                if let Some(Err(error)) = done && !error.is_cancelled() { return Err(error.into()); }
            }
            frame = reloads.next() => {
                write_frame(&mut writer, &frame).await?;
            }
            command = task_requests.recv(), if tasks_enabled => {
                if let Some(frame) = command.and_then(|command| pending.prepare(command)) {
                    frame.write(&mut writer).await?;
                }
            },
            done = tasks.join_next(), if !tasks.is_empty() => {
                let (sequence, frame) = done.expect("nonempty task set").context("plugin action terminated unexpectedly")?;
                cancellations.remove(sequence);
                encode_reply(frame)?.write(&mut writer).await?;
            }
            (frame, written) = streams.next_output(&mut stream_events) => {
                if let Some(frame) = frame {
                    write_frame(&mut writer, &frame).await?;
                }
                if let Some(written) = written {
                    let _ = written.send(());
                }
            }
            }
        }
    }.await;
    drop(task_requests);
    drop(pending);
    drop(stream_events);
    bridge.shutdown();
    tokio::join!(
        tasks.shutdown(),
        streams.shutdown(),
        reloads.shutdown(),
        provider_tasks.shutdown()
    );
    if shutdown?
        && let Some(stop) = hooks.stop
        && let Err(error) = stop().await
    {
        let _ = write_frame(
            &mut writer,
            &WorkerFrame::ShutdownFailed {
                message: hook_error(&error),
            },
        )
        .await;
        return Err(error.context("plugin on_stop failed"));
    }
    Ok(())
}

fn hook_error(error: &anyhow::Error) -> String {
    format!("{error:#}").chars().take(2048).collect()
}

fn encode_reply(frame: WorkerFrame) -> Result<EncodedFrame> {
    match EncodedFrame::new(&frame) {
        Ok(encoded) => Ok(encoded),
        Err(error) => match frame {
            WorkerFrame::Ready { .. }
            | WorkerFrame::StartupFailed { .. }
            | WorkerFrame::ShutdownFailed { .. }
            | WorkerFrame::Reloaded { .. }
            | WorkerFrame::TaskRequest { .. }
            | WorkerFrame::TaskProgress { .. }
            | WorkerFrame::BridgeOpen { .. }
            | WorkerFrame::BridgePacket { .. }
            | WorkerFrame::StreamEvent { .. }
            | WorkerFrame::StreamClosed { .. } => Err(error),
            WorkerFrame::Result {
                sequence,
                request_id,
                ..
            }
            | WorkerFrame::Error {
                sequence,
                request_id,
                ..
            } => EncodedFrame::new(&WorkerFrame::Error {
                sequence,
                request_id,
                code: CallCode::ResourceExhausted,
                message: "response exceeds IPC frame limit; action was already dispatched".into(),
            }),
        },
    }
}

#[cfg(test)]
mod config_tests;
#[cfg(test)]
mod stream_tests;
#[cfg(test)]
mod task_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn call_error_codes_roundtrip_without_changing_legacy_values() -> Result<()> {
        for (code, wire) in [
            (CallCode::InvalidArgument, "invalid_argument"),
            (CallCode::NotFound, "not_found"),
            (CallCode::ResourceExhausted, "resource_exhausted"),
            (CallCode::Internal, "internal"),
            (CallCode::Unavailable, "unavailable"),
            (CallCode::OutcomeUnknown, "outcome_unknown"),
        ] {
            let encoded = serde_json::to_value(code)?;
            assert_eq!(encoded, wire);
            let decoded: CallCode = serde_json::from_value(encoded)?;
            assert_eq!(
                std::mem::discriminant(&decoded),
                std::mem::discriminant(&code)
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn hooks_run_once_after_valid_hello_and_before_ready_and_stop() -> Result<()> {
        use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
        let state = Arc::new(AtomicUsize::new(0));
        let (start, stop, handler) = (state.clone(), state.clone(), state.clone());
        let hooks = Hooks::default()
            .on_start(move || async move {
                assert_eq!(start.fetch_add(1, SeqCst), 0);
                Ok(())
            })
            .on_stop(move || async move {
                assert_eq!(stop.fetch_add(1, SeqCst), 2);
                Ok(())
            });
        let (host, reader) = tokio::sync::mpsc::channel(4);
        let (writer, mut replies) = tokio::io::duplex(1024);
        let serving = tokio::spawn(serve_frames(
            reader,
            writer,
            "demo",
            "1.0.0",
            vec![],
            None,
            None,
            move |_, _| {
                let handler = handler.clone();
                async move {
                    assert_eq!(handler.fetch_add(1, SeqCst), 1);
                    Ok(Object::new())
                }
            },
            hooks,
        ));
        host.send(Ok(HostFrame::Hello {
            ipc_major: IPC_MAJOR,
            task_protocol: 0,
            stream_protocol: 0,
            reload_protocol: 0,
            bridge_protocol: 0,
            task_progress_protocol: 0,
            task_cancel_protocol: 0,
        }))
        .await?;
        assert!(matches!(
            read_frame(&mut replies).await?,
            Some(WorkerFrame::Ready { .. })
        ));
        assert_eq!(state.load(SeqCst), 1);
        host.send(Ok(HostFrame::Call {
            sequence: 1,
            request_id: "before-stop".into(),
            action: "x".into(),
            input: Object::new(),
            task_id: None,
            task_generation: None,
        }))
        .await?;
        assert!(matches!(
            read_frame(&mut replies).await?,
            Some(WorkerFrame::Result { sequence: 1, .. })
        ));
        host.send(Ok(HostFrame::Shutdown)).await?;
        serving.await??;
        assert_eq!(state.load(SeqCst), 3);
        Ok(())
    }

    #[tokio::test]
    async fn hook_errors_do_not_publish_ready_or_claim_normal_shutdown() -> Result<()> {
        for start_failure in [true, false] {
            let hooks = Hooks::default()
                .on_start(move || async move {
                    if start_failure {
                        bail!("start fixture failure");
                    }
                    Ok(())
                })
                .on_stop(move || async move { bail!("stop fixture failure") });
            let (host, reader) = tokio::sync::mpsc::channel(4);
            let (writer, mut replies) = tokio::io::duplex(1024);
            let serving = tokio::spawn(serve_frames(
                reader,
                writer,
                "demo",
                "1.0.0",
                vec![],
                None,
                None,
                |_, _| async { Ok(Object::new()) },
                hooks,
            ));
            host.send(Ok(HostFrame::Hello {
                ipc_major: IPC_MAJOR,
                task_protocol: 0,
                stream_protocol: 0,
                reload_protocol: 0,
                bridge_protocol: 0,
                task_progress_protocol: 0,
                task_cancel_protocol: 0,
            }))
            .await?;
            if start_failure {
                assert!(
                    matches!(read_frame(&mut replies).await?, Some(WorkerFrame::StartupFailed { message }) if message == "start fixture failure")
                );
            } else {
                assert!(matches!(
                    read_frame(&mut replies).await?,
                    Some(WorkerFrame::Ready { .. })
                ));
                host.send(Ok(HostFrame::Shutdown)).await?;
                assert!(
                    matches!(read_frame(&mut replies).await?, Some(WorkerFrame::ShutdownFailed { message }) if message == "stop fixture failure")
                );
            }
            assert!(serving.await?.is_err());
        }
        Ok(())
    }

    #[tokio::test]
    async fn invalid_hello_does_not_run_start_hook() -> Result<()> {
        let (host, reader) = tokio::sync::mpsc::channel(1);
        let (writer, mut replies) = tokio::io::duplex(1024);
        host.send(Ok(HostFrame::Hello {
            ipc_major: IPC_MAJOR + 1,
            task_protocol: 0,
            stream_protocol: 0,
            reload_protocol: 0,
            bridge_protocol: 0,
            task_progress_protocol: 0,
            task_cancel_protocol: 0,
        }))
        .await?;
        let hooks = Hooks::default().on_start(|| async {
            panic!("startup should not run");
        });
        assert!(
            serve_frames(
                reader,
                writer,
                "demo",
                "1.0.0",
                vec![],
                None,
                None,
                |_, _| async { Ok(Object::new()) },
                hooks
            )
            .await
            .is_err()
        );
        assert!(read_frame::<_, WorkerFrame>(&mut replies).await?.is_none());
        Ok(())
    }

    #[tokio::test]
    async fn rejects_encoded_oversize_and_preserves_response_identity() -> Result<()> {
        let output =
            Object::from_iter([("text".into(), Value::String("\0".repeat(MAX_FRAME / 6 + 1)))]);
        assert!(
            EncodedFrame::new(&HostFrame::Call {
                sequence: 9,
                request_id: "test-9".into(),
                action: "echo".into(),
                input: output.clone(),
                task_id: None,
                task_generation: None,
            })
            .is_err()
        );
        let frame = encode_reply(WorkerFrame::Result {
            sequence: 9,
            request_id: "test-9".into(),
            output,
        })?;
        let (mut tx, mut rx) = tokio::io::duplex(1024);
        frame.write(&mut tx).await?;
        assert!(
            matches!(read_frame(&mut rx).await?, Some(WorkerFrame::Error {sequence: 9, request_id, code: CallCode::ResourceExhausted, ..}) if request_id == "test-9")
        );
        Ok(())
    }

    #[tokio::test]
    async fn accepts_multiple_frames_and_rejects_oversize_before_allocating() -> Result<()> {
        let (mut input, mut output) = tokio::io::duplex(1000);
        write_frame(
            &mut input,
            &HostFrame::Hello {
                ipc_major: IPC_MAJOR,
                task_protocol: 0,
                stream_protocol: 0,
                reload_protocol: 0,
                bridge_protocol: 0,
                task_progress_protocol: 0,
                task_cancel_protocol: 0,
            },
        )
        .await?;
        write_frame(&mut input, &HostFrame::Shutdown).await?;
        input
            .write_all(&((MAX_FRAME + 1) as u32).to_be_bytes())
            .await?;
        assert!(matches!(
            read_frame(&mut output).await?,
            Some(HostFrame::Hello {
                ipc_major: IPC_MAJOR,
                task_protocol: 0,
                stream_protocol: 0,
                reload_protocol: 0,
                bridge_protocol: 0,
                task_progress_protocol: 0,
                task_cancel_protocol: 0,
            })
        ));
        assert!(matches!(
            read_frame(&mut output).await?,
            Some(HostFrame::Shutdown)
        ));
        assert!(read_frame::<_, HostFrame>(&mut output).await.is_err());
        Ok(())
    }
}
