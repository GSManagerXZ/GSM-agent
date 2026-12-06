use crate::WorkerFrame;
use serde::{Deserialize, Serialize};
use std::{collections::HashMap, fmt, future::Future, pin::Pin, sync::Arc};
use tokio::{
    sync::{mpsc, oneshot},
    task::{AbortHandle, Id, JoinError, JoinSet},
};

pub const STREAM_PROTOCOL: u32 = 1;
pub const MAX_STREAMS: usize = 16;
pub const MAX_STREAM_PAYLOAD: usize = 64 * 1024;
const INPUT_CAPACITY: usize = 16;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum StreamMethod {
    TerminalAttach,
    FileTransfer,
    ResourceWatch,
}

impl StreamMethod {
    pub const fn path(self) -> &'static str {
        match self {
            Self::TerminalAttach => "/gsm.agent.v1.TerminalService/Attach",
            Self::FileTransfer => crate::file_transfer::METHOD,
            Self::ResourceWatch => crate::resource::RESOURCE_WATCH_METHOD,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum StreamCode {
    InvalidArgument,
    NotFound,
    Unavailable,
    ResourceExhausted,
    Internal,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub struct StreamError {
    pub code: StreamCode,
    pub message: String,
}

impl fmt::Display for StreamError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for StreamError {}

impl StreamError {
    fn new(code: StreamCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    fn closed() -> Self {
        Self::new(StreamCode::Unavailable, "Worker 流已关闭")
    }

    fn payload_limit() -> Self {
        Self::new(StreamCode::ResourceExhausted, "流载荷超出大小上限")
    }
}

/// Worker 处理器持有的流两端，可在同一处理器中并行处理输入与输出。
pub struct StreamPeer {
    input: mpsc::Receiver<Vec<u8>>,
    output: StreamOutput,
}

impl StreamPeer {
    pub fn split(self) -> (mpsc::Receiver<Vec<u8>>, StreamOutput) {
        (self.input, self.output)
    }
}

pub struct StreamOutput {
    stream_id: u64,
    credits: mpsc::Receiver<()>,
    events: mpsc::Sender<Event>,
}

impl StreamOutput {
    /// 等待一个输出额度并写出一帧。提交后放弃等待不撤销已排队的帧。
    pub async fn send(&mut self, payload: Vec<u8>) -> Result<(), StreamError> {
        if payload.len() > MAX_STREAM_PAYLOAD {
            return Err(StreamError::payload_limit());
        }
        // 先保留邮箱名额，取得信用后立即提交；取消等待不会吞掉未用的信用。
        let permit = self
            .events
            .reserve()
            .await
            .map_err(|_| StreamError::closed())?;
        self.credits.recv().await.ok_or_else(StreamError::closed)?;
        let (written, result) = oneshot::channel();
        permit.send(Event {
            stream_id: self.stream_id,
            payload,
            written,
        });
        result.await.map_err(|_| StreamError::closed())
    }
}

type StreamResult = Result<(), StreamError>;
type StreamFuture = Pin<Box<dyn Future<Output = StreamResult> + Send>>;
type StreamHandler = dyn Fn(StreamMethod, Vec<u8>, StreamPeer) -> StreamFuture + Send + Sync;

pub(crate) struct Extension {
    pub methods: Vec<StreamMethod>,
    handler: Arc<StreamHandler>,
}

impl Extension {
    pub fn new<F, Fut>(methods: Vec<StreamMethod>, on_stream: F) -> Self
    where
        F: Fn(StreamMethod, Vec<u8>, StreamPeer) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = StreamResult> + Send + 'static,
    {
        Self {
            methods,
            handler: Arc::new(move |method, payload, peer| {
                Box::pin(on_stream(method, payload, peer))
            }),
        }
    }
}

pub(crate) struct Event {
    stream_id: u64,
    payload: Vec<u8>,
    written: oneshot::Sender<()>,
}

struct Pipes {
    input: mpsc::Sender<Vec<u8>>,
    credits: mpsc::Sender<()>,
    poll_pending: bool,
}

enum State {
    Active(Pipes),
    Closing(Option<StreamError>),
}

struct Stream {
    handle: AbortHandle,
    state: State,
}

pub(crate) struct Streams {
    extension: Option<Extension>,
    last_open: u64,
    active: HashMap<u64, Stream>,
    tasks: JoinSet<StreamResult>,
    events: mpsc::Sender<Event>,
}

impl Streams {
    pub fn new(extension: Option<Extension>) -> (Self, mpsc::Receiver<Event>) {
        let (events, receiver) = mpsc::channel(MAX_STREAMS);
        (
            Self {
                extension,
                last_open: 0,
                active: HashMap::new(),
                tasks: JoinSet::new(),
                events,
            },
            receiver,
        )
    }

    pub fn open(
        &mut self,
        stream_id: u64,
        method: StreamMethod,
        payload: Vec<u8>,
    ) -> anyhow::Result<Option<WorkerFrame>> {
        // 有界水位防止旧 ID 的迟到帧被交给新流，无需永久保留已关闭 ID。
        anyhow::ensure!(stream_id > self.last_open, "流 ID 必须非零且严格递增");
        self.last_open = stream_id;
        let Some(extension) = self
            .extension
            .as_ref()
            .filter(|e| e.methods.contains(&method))
        else {
            return Ok(Some(close_frame(
                stream_id,
                Some(StreamError::new(StreamCode::Unavailable, "未协商此流方法")),
            )));
        };
        if payload.len() > MAX_STREAM_PAYLOAD {
            return Ok(Some(close_frame(
                stream_id,
                Some(StreamError::payload_limit()),
            )));
        }
        if self.active.len() >= MAX_STREAMS {
            return Ok(Some(close_frame(
                stream_id,
                Some(StreamError::new(
                    StreamCode::ResourceExhausted,
                    "Worker 并发流已达上限",
                )),
            )));
        }
        let (input, incoming) = mpsc::channel(INPUT_CAPACITY);
        let (credits, credit_rx) = mpsc::channel(1);
        let peer = StreamPeer {
            input: incoming,
            output: StreamOutput {
                stream_id,
                credits: credit_rx,
                events: self.events.clone(),
            },
        };
        let handler = extension.handler.clone();
        let handle = self
            .tasks
            .spawn(async move { handler(method, payload, peer).await });
        self.active.insert(
            stream_id,
            Stream {
                handle,
                state: State::Active(Pipes {
                    input,
                    credits,
                    poll_pending: false,
                }),
            },
        );
        Ok(None)
    }

    pub fn input(&mut self, stream_id: u64, payload: Vec<u8>) {
        let Some(Stream {
            state: State::Active(pipes),
            ..
        }) = self.active.get_mut(&stream_id)
        else {
            return;
        };
        if payload.len() > MAX_STREAM_PAYLOAD {
            self.close(stream_id, Some(StreamError::payload_limit()));
        } else if let Err(mpsc::error::TrySendError::Full(_)) = pipes.input.try_send(payload) {
            self.close(
                stream_id,
                Some(StreamError::new(
                    StreamCode::ResourceExhausted,
                    "流输入队列已满",
                )),
            );
        }
        // 处理器可以主动丢弃输入端而仅订阅输出。
    }

    pub fn poll(&mut self, stream_id: u64) {
        let Some(Stream {
            state: State::Active(pipes),
            ..
        }) = self.active.get_mut(&stream_id)
        else {
            return;
        };
        if pipes.poll_pending {
            self.close(
                stream_id,
                Some(StreamError::new(
                    StreamCode::InvalidArgument,
                    "前一个流输出额度尚未完成",
                )),
            );
        } else if pipes.credits.try_send(()).is_ok() {
            pipes.poll_pending = true;
        }
    }

    pub fn close(&mut self, stream_id: u64, error: Option<StreamError>) {
        if let Some(stream) = self.active.get_mut(&stream_id)
            && matches!(stream.state, State::Active(_))
        {
            stream.state = State::Closing(error);
            stream.handle.abort();
        }
    }

    pub async fn next_output(
        &mut self,
        events: &mut mpsc::Receiver<Event>,
    ) -> (Option<WorkerFrame>, Option<oneshot::Sender<()>>) {
        tokio::select! {
            // 已提交的事件先于处理器自然结束；取消态仍会丢弃该流的排队事件。
            biased;
            Some(event) = events.recv() => match self.event(event) {
                Some((frame, written)) => (Some(frame), Some(written)),
                None => (None, None),
            },
            result = self.tasks.join_next_with_id(), if !self.tasks.is_empty() => (Some(self.finish(result.expect("nonempty stream set"))), None),
        }
    }

    fn finish(&mut self, result: Result<(Id, StreamResult), JoinError>) -> WorkerFrame {
        let (id, error) = match result {
            Ok((id, result)) => (id, result.err()),
            Err(error) => (
                error.id(),
                Some(StreamError::new(
                    StreamCode::Internal,
                    "插件流处理器意外退出",
                )),
            ),
        };
        let stream_id = *self
            .active
            .iter()
            .find(|(_, stream)| stream.handle.id() == id)
            .expect("joined stream is tracked")
            .0;
        let stream = self
            .active
            .remove(&stream_id)
            .expect("tracked stream exists");
        close_frame(
            stream_id,
            match stream.state {
                State::Active(_) => error,
                State::Closing(error) => error,
            },
        )
    }

    pub fn event(&mut self, event: Event) -> Option<(WorkerFrame, oneshot::Sender<()>)> {
        let Stream {
            state: State::Active(pipes),
            ..
        } = self.active.get_mut(&event.stream_id)?
        else {
            return None;
        };
        if !pipes.poll_pending {
            return None;
        }
        pipes.poll_pending = false;
        Some((
            WorkerFrame::StreamEvent {
                stream_id: event.stream_id,
                payload: event.payload,
            },
            event.written,
        ))
    }

    pub async fn shutdown(&mut self) {
        self.active.clear();
        self.tasks.shutdown().await;
    }
}

fn close_frame(stream_id: u64, error: Option<StreamError>) -> WorkerFrame {
    WorkerFrame::StreamClosed {
        stream_id,
        error: error.map(|mut error| {
            error.message = error.message.chars().take(2048).collect();
            error
        }),
    }
}
