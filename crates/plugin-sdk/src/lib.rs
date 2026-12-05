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
    loop {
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
                Some(HostFrame::Shutdown) | None => break,
                Some(HostFrame::Hello { .. }) => bail!("unexpected hello after ready"),
            },
            done = tasks.join_next(), if !tasks.is_empty() => {
                let frame = done.expect("nonempty task set").context("plugin action terminated unexpectedly")?;
                encode_reply(frame)?.write(&mut writer).await?;
            }
        }
    }
    tasks.shutdown().await;
    Ok(())
}

fn encode_reply(frame: WorkerFrame) -> Result<EncodedFrame> {
    match EncodedFrame::new(&frame) {
        Ok(encoded) => Ok(encoded),
        Err(error) => match frame {
            WorkerFrame::Ready { .. } => Err(error),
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
