use anyhow::{Context, Result};
use gsm_plugin_sdk::{
    HostFrame, MAX_STREAM_PAYLOAD, MAX_STREAMS, StreamCode, StreamError, StreamMethod, write_frame,
};
use std::collections::BTreeMap;
use tokio::{
    process::ChildStdin,
    sync::{mpsc, oneshot},
    time::timeout,
};

use super::WRITE_LIMIT;

type Event = std::result::Result<Option<Vec<u8>>, StreamError>;
type OpenReply = std::result::Result<(u64, mpsc::Receiver<Event>), StreamError>;

pub fn unavailable() -> StreamError {
    StreamError {
        code: StreamCode::Unavailable,
        message: "终端流已断开；可重新附着，但不会重发输入".into(),
    }
}

fn overloaded() -> StreamError {
    StreamError {
        code: StreamCode::ResourceExhausted,
        message: "Worker 流队列或订阅数已达上限".into(),
    }
}

pub enum Command {
    Open {
        method: StreamMethod,
        payload: Vec<u8>,
        reply: oneshot::Sender<OpenReply>,
    },
    Poll(u64),
    Input(u64, Vec<u8>),
}

#[derive(Clone)]
pub struct Queue(mpsc::Sender<Command>);

pub struct PendingOpen {
    queue: Queue,
    reply: oneshot::Receiver<OpenReply>,
}

impl Queue {
    pub fn channel() -> (Self, mpsc::Receiver<Command>) {
        let (tx, rx) = mpsc::channel(2 * MAX_STREAMS);
        (Self(tx), rx)
    }

    pub fn open(
        &self,
        method: StreamMethod,
        payload: Vec<u8>,
    ) -> std::result::Result<PendingOpen, StreamError> {
        let (reply, receiver) = oneshot::channel();
        self.0
            .try_send(Command::Open {
                method,
                payload,
                reply,
            })
            .map_err(|error| match error {
                mpsc::error::TrySendError::Closed(_) => unavailable(),
                mpsc::error::TrySendError::Full(_) => overloaded(),
            })?;
        Ok(PendingOpen {
            queue: self.clone(),
            reply: receiver,
        })
    }
}

impl PendingOpen {
    pub async fn split(self) -> std::result::Result<(Input, Output), StreamError> {
        let (id, events) = self.reply.await.map_err(|_| unavailable())??;
        Ok((
            Input {
                id,
                queue: self.queue.clone(),
            },
            Output {
                id,
                queue: self.queue,
                events,
                waiting: false,
            },
        ))
    }
}

pub struct Input {
    id: u64,
    queue: Queue,
}

impl Input {
    pub async fn send(&self, payload: Vec<u8>) -> std::result::Result<(), StreamError> {
        self.queue
            .0
            .send(Command::Input(self.id, payload))
            .await
            .map_err(|_| unavailable())
    }
}

pub struct Output {
    id: u64,
    queue: Queue,
    events: mpsc::Receiver<Event>,
    waiting: bool,
}

impl Output {
    pub async fn next(&mut self) -> Event {
        if !self.waiting {
            // Worker 可能已发出最终回执，此时直接取，不另发额度。
            if let Ok(event) = self.events.try_recv() {
                return event;
            }
            if self.queue.0.send(Command::Poll(self.id)).await.is_err() {
                return self
                    .events
                    .try_recv()
                    .unwrap_or_else(|_| Err(unavailable()));
            }
            self.waiting = true;
        }
        let result = self
            .events
            .recv()
            .await
            .unwrap_or_else(|| Err(unavailable()));
        self.waiting = false;
        result
    }
}

struct Subscriber {
    sender: mpsc::Sender<Event>,
    credit: bool,
}

#[derive(Default)]
pub struct Streams {
    counter: u64,
    entries: BTreeMap<u64, Subscriber>,
}

impl Streams {
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub async fn dispatch(&mut self, writer: &mut ChildStdin, command: Command) -> Result<()> {
        match command {
            Command::Open {
                method,
                payload,
                reply,
            } => {
                if reply.is_closed() {
                    return Ok(());
                }
                if self.entries.len() >= MAX_STREAMS || payload.len() > MAX_STREAM_PAYLOAD {
                    let _ = reply.send(Err(overloaded()));
                    return Ok(());
                }
                let id = self.counter.checked_add(1).context("Worker 流 ID 已耗尽")?;
                self.counter = id;
                // 缓冲一个有额度的消息，以及可能紧随其后的终态。
                let (sender, events) = mpsc::channel(2);
                send(
                    writer,
                    HostFrame::StreamOpen {
                        stream_id: id,
                        method,
                        payload,
                    },
                )
                .await?;
                self.entries.insert(
                    id,
                    Subscriber {
                        sender,
                        credit: false,
                    },
                );
                let _ = reply.send(Ok((id, events)));
            }
            Command::Poll(id) => {
                if let Some(sub) = self.entries.get_mut(&id)
                    && !sub.sender.is_closed()
                    && !sub.credit
                {
                    send(writer, HostFrame::StreamPoll { stream_id: id }).await?;
                    sub.credit = true;
                }
            }
            Command::Input(id, payload) => {
                if self
                    .entries
                    .get(&id)
                    .is_some_and(|sub| !sub.sender.is_closed())
                {
                    if payload.len() > MAX_STREAM_PAYLOAD {
                        self.finish(id, Some(overloaded()));
                        send(writer, HostFrame::StreamCancel { stream_id: id }).await?;
                    } else {
                        send(
                            writer,
                            HostFrame::StreamInput {
                                stream_id: id,
                                payload,
                            },
                        )
                        .await?;
                    }
                }
            }
        }
        Ok(())
    }

    pub async fn output(
        &mut self,
        writer: &mut ChildStdin,
        id: u64,
        payload: Vec<u8>,
    ) -> Result<()> {
        let Some(sub) = self.entries.get_mut(&id) else {
            return Ok(());
        };
        if !sub.credit || payload.len() > MAX_STREAM_PAYLOAD {
            self.finish(
                id,
                Some(StreamError {
                    code: StreamCode::Internal,
                    message: "Worker 返回了未授予额度或越界的终端帧".into(),
                }),
            );
            send(writer, HostFrame::StreamCancel { stream_id: id }).await?;
        } else {
            sub.credit = false;
            let _ = sub.sender.try_send(Ok(Some(payload)));
        }
        Ok(())
    }

    pub fn finish(&mut self, id: u64, error: Option<StreamError>) {
        if let Some(sub) = self.entries.remove(&id) {
            let _ = sub.sender.try_send(error.map_or(Ok(None), Err));
        }
    }

    pub async fn prune(&mut self, writer: &mut ChildStdin) -> Result<()> {
        let closed: Vec<_> = self
            .entries
            .iter()
            .filter_map(|(&id, sub)| sub.sender.is_closed().then_some(id))
            .collect();
        for id in closed {
            self.entries.remove(&id);
            send(writer, HostFrame::StreamCancel { stream_id: id }).await?;
        }
        Ok(())
    }

    pub async fn retire(&mut self, writer: &mut ChildStdin) -> Result<()> {
        let ids: Vec<_> = self.entries.keys().copied().collect();
        for &id in &ids {
            self.finish(id, Some(unavailable()));
        }
        timeout(WRITE_LIMIT, async {
            for id in ids {
                write_frame(writer, &HostFrame::StreamCancel { stream_id: id }).await?;
            }
            Ok::<(), anyhow::Error>(())
        })
        .await
        .context("向已退役 Worker 取消流超时")??;
        Ok(())
    }
}

async fn send(writer: &mut ChildStdin, frame: HostFrame) -> Result<()> {
    timeout(WRITE_LIMIT, write_frame(writer, &frame))
        .await
        .context("Worker 流 IPC 写入超时")?
}
