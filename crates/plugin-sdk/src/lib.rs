use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Map, Value};
use std::future::Future;
use std::sync::Arc;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::task::JoinSet;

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
    },
    Call {
        sequence: u64,
        request_id: String,
        action: String,
        input: Object,
    },
    Shutdown,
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
}

impl Hooks {
    /// 有效 Hello 后、Ready 前运行一次。返回错误时不会发布能力；部分初始化由插件自行回滚。
    pub fn on_start<F, Fut>(mut self, hook: F) -> Self
    where
        F: FnOnce() -> Fut + Send + 'static,
        Fut: Future<Output = Result<()>> + Send + 'static,
    {
        self.start = Some(Box::new(move || Box::pin(hook())));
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
    // 专用线程不依赖 Tokio 的 stdin 阻塞任务结束；宿主断开时控制通道自然关闭。
    let (incoming, receiver) = tokio::sync::mpsc::channel(MAX_ACTIVE_CALLS);
    std::thread::spawn(move || read_stdin(incoming));
    serve_frames(
        receiver,
        tokio::io::stdout(),
        plugin_id,
        version,
        actions,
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
    handler: F,
    hooks: Hooks,
) -> Result<()>
where
    W: AsyncWrite + Unpin,
    F: Fn(Call) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = std::result::Result<Object, CallError>> + Send + 'static,
{
    match reader.recv().await.transpose()? {
        Some(HostFrame::Hello {
            ipc_major: IPC_MAJOR,
        }) => (),
        _ => bail!("missing or incompatible host hello"),
    }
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
        },
    )
    .await?;
    let handler = Arc::new(handler);
    let mut tasks = JoinSet::new();
    let shutdown = loop {
        tokio::select! {
            incoming = reader.recv() => match incoming.transpose()? {
                Some(HostFrame::Call {sequence, request_id, action, input}) => {
                    if tasks.len() >= MAX_ACTIVE_CALLS {
                        write_frame(&mut writer, &WorkerFrame::Error {sequence, request_id, code: CallCode::ResourceExhausted, message: "worker call limit reached".into()}).await?;
                    } else {
                        let handle = handler.clone();
                        tasks.spawn(async move {
                            match handle(Call {request_id: request_id.clone(), action, input}).await {
                                Ok(output) => WorkerFrame::Result {sequence, request_id, output},
                                Err(CallError {code, message}) => WorkerFrame::Error {sequence, request_id, code, message},
                            }
                        });
                    }
                }
                Some(HostFrame::Shutdown) => break true,
                None => break false,
                Some(HostFrame::Hello { .. }) => bail!("unexpected hello after ready"),
            },
            done = tasks.join_next(), if !tasks.is_empty() => {
                let frame = done.expect("nonempty task set").context("plugin action terminated unexpectedly")?;
                encode_reply(frame)?.write(&mut writer).await?;
            }
        }
    };
    tasks.shutdown().await;
    if shutdown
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
            | WorkerFrame::ShutdownFailed { .. } => Err(error),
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
mod tests {
    use super::*;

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
            move |_| {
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
                |_| async { Ok(Object::new()) },
                hooks,
            ));
            host.send(Ok(HostFrame::Hello {
                ipc_major: IPC_MAJOR,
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
                |_| async { Ok(Object::new()) },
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
                input: output.clone()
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
                ipc_major: IPC_MAJOR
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
