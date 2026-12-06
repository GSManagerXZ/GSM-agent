mod history;

use super::{Call, Operation, READ_LIMIT, Reply, validate_reference};
use crate::{
    activation::Link,
    wire::{Command, Fault},
};
use gsm_node_api::proto::{
    self, terminal_event::Frame as Event, terminal_request::Frame as Client,
};
use gsm_plugin_sdk::{
    CallCode, MAX_STREAM_PAYLOAD, StreamCode, StreamError, StreamOutput, StreamPeer,
};
use gsm_pty_runtime::{MAX_COLS, MAX_ROWS, RunRef};
use prost::Message;
use std::time::Duration;
use tokio::{
    sync::mpsc,
    time::{MissedTickBehavior, interval, sleep},
};
use uuid::Uuid;

const READ_BUDGET: usize = READ_LIMIT;
const READ_INTERVAL: Duration = Duration::from_millis(70);
const IPC_LIMIT: Duration = Duration::from_secs(2);

pub(crate) async fn serve(link: Link, first: Vec<u8>, peer: StreamPeer) -> Result<(), StreamError> {
    let Client::Open(open) = client_frame(&first)? else {
        return Err(invalid("首帧必须是终端 Open"));
    };
    let target = open
        .run
        .ok_or_else(|| invalid("终端 Open 未指定运行代次"))?;
    let target = RunRef {
        instance_id: target.instance_id,
        run_id: Uuid::parse_str(&target.run_id).map_err(|_| invalid("runId 不是 UUID"))?,
    };
    validate_reference(&target).map_err(stream_fault)?;
    let cursor = open.after_seq.unwrap_or(0);
    let mut subscription = Subscription {
        link,
        target,
        id: Uuid::new_v4(),
    };
    let Reply::Window { first, next, gap } = subscription
        .request(Call::Subscribe { after_seq: cursor })
        .await?
    else {
        return Err(unexpected("核对 PTY 附着回执"));
    };
    let window = history::Batch::window(cursor, first, next, gap)?;
    let (incoming, mut outgoing) = peer.split();
    let (acks, buffered) = mpsc::channel(1);
    let result = tokio::select! {
        result = output(&subscription, &mut outgoing, buffered, window, cursor) => result,
        result = control(&subscription, incoming, acks) => result,
        result = keepalive(&subscription) => result,
    };
    if matches!(subscription.request(Call::Detach).await, Ok(Reply::Done)) {
        subscription.id = Uuid::nil();
    }
    result
}

struct Subscription {
    link: Link,
    target: RunRef,
    id: Uuid,
}
impl Subscription {
    async fn request(&self, call: Call) -> Result<Reply, StreamError> {
        let reply = self
            .link
            .request(
                Command::Terminal {
                    operation: Operation {
                        target: self.target.clone(),
                        subscription_id: self.id,
                        call,
                    },
                },
                IPC_LIMIT,
            )
            .await
            .map_err(|error| {
                unavailable(format!("终端 IPC 回执丢失，不会重发操作：{}", error.source))
            })?
            .map_err(stream_fault)?;
        serde_json::from_value(reply).map_err(|_| unexpected("解析终端 IPC 回执"))
    }
}
impl Drop for Subscription {
    fn drop(&mut self) {
        if self.id.is_nil() {
            return;
        }
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let link = self.link.clone();
        let operation = Operation {
            target: self.target.clone(),
            subscription_id: self.id,
            call: Call::Detach,
        };
        // Worker 断开最多回收订阅；强杀时由 Runner 租约回收。
        runtime.spawn(async move {
            let _ = link
                .request(Command::Terminal { operation }, IPC_LIMIT)
                .await;
        });
    }
}

async fn keepalive(subscription: &Subscription) -> Result<(), StreamError> {
    let mut ticks = interval(Duration::from_secs(3));
    ticks.set_missed_tick_behavior(MissedTickBehavior::Delay);
    ticks.tick().await;
    loop {
        ticks.tick().await;
        if !matches!(subscription.request(Call::KeepAlive).await?, Reply::Done) {
            return Err(unexpected("确认 PTY 租约"));
        }
    }
}

async fn output(
    subscription: &Subscription,
    outgoing: &mut StreamOutput,
    mut acks: mpsc::Receiver<Event>,
    mut batch: history::Batch,
    mut cursor: u64,
) -> Result<(), StreamError> {
    send(
        outgoing,
        Event::Attached(proto::RunRef {
            instance_id: subscription.target.instance_id.clone(),
            run_id: subscription.target.run_id.to_string(),
        }),
    )
    .await?;
    loop {
        if let Ok(ack) = acks.try_recv() {
            send(outgoing, ack).await?;
        }
        if let Some((frame, advances_to)) = batch.next() {
            let terminal = matches!(frame, Event::Exited(_));
            send(outgoing, frame).await?;
            if let Some(seq) = advances_to {
                cursor = seq;
            }
            if terminal {
                return Ok(());
            }
            continue;
        }
        let should_wait = cursor >= batch.last_seq();
        let read = async {
            if should_wait {
                sleep(READ_INTERVAL).await;
            }
            match subscription
                .request(Call::Read { after_seq: cursor })
                .await?
            {
                Reply::Output {
                    first,
                    next,
                    gap,
                    chunks,
                    exited,
                } => history::Batch::new(cursor, first, next, gap, chunks, exited),
                _ => Err(unexpected("核对 PTY 输出回执")),
            }
        };
        tokio::pin!(read);
        batch = loop {
            tokio::select! {
                result = &mut read => break result?,
                Some(ack) = acks.recv() => send(outgoing, ack).await?,
            }
        };
    }
}

async fn control(
    subscription: &Subscription,
    mut incoming: mpsc::Receiver<Vec<u8>>,
    acks: mpsc::Sender<Event>,
) -> Result<(), StreamError> {
    while let Some(frame) = incoming.recv().await {
        let frame = client_frame(&frame)?;
        let id = match &frame {
            Client::Open(_) => return Err(invalid("已经打开终端，不能切换运行")),
            Client::Input(input) => input.id,
            Client::Resize(resize) => resize.id,
        };
        if id == 0 {
            return Err(invalid("终端控制 ID 必须非零"));
        }
        // 若下游拒绝回执，仍未派发下一帧的副作用。
        let slot = acks
            .reserve()
            .await
            .map_err(|_| unavailable("终端输出已关闭，未派发后续控制帧"))?;
        let event = match frame {
            Client::Input(input) => {
                let len = input.data.len();
                if !(1..=READ_LIMIT).contains(&len) {
                    return Err(invalid("输入字节数越界"));
                }
                let input_id = Uuid::new_v4();
                match subscription
                    .request(Call::Input {
                        input_id,
                        bytes: input.data,
                    })
                    .await?
                {
                    Reply::Input {
                        input_id: confirmed,
                        count,
                    } if confirmed == input_id && count == len => Event::AcceptedInputId(id),
                    _ => return Err(unavailable("无法确认完整输入，不会重新发送")),
                }
            }
            Client::Resize(size) => {
                let cols = if size.cols > u32::from(MAX_COLS) {
                    0
                } else {
                    size.cols as u16
                };
                let rows = if size.rows > u32::from(MAX_ROWS) {
                    0
                } else {
                    size.rows as u16
                };
                match subscription.request(Call::Resize { cols, rows }).await? {
                    Reply::Size {
                        applied,
                        cols,
                        rows,
                        error,
                    } => Event::Resized(proto::Resized {
                        id,
                        applied,
                        cols: cols.into(),
                        rows: rows.into(),
                        error: error.unwrap_or_default(),
                    }),
                    _ => return Err(unavailable("无法核对窗口调整，不会重新发送")),
                }
            }
            Client::Open(_) => unreachable!(),
        };
        slot.send(event);
    }
    Ok(())
}

async fn send(outgoing: &mut StreamOutput, frame: Event) -> Result<(), StreamError> {
    outgoing
        .send(proto::TerminalEvent { frame: Some(frame) }.encode_to_vec())
        .await
}
fn client_frame(payload: &[u8]) -> Result<Client, StreamError> {
    if payload.len() > MAX_STREAM_PAYLOAD {
        return Err(invalid("终端帧过大"));
    }
    proto::TerminalRequest::decode(payload)
        .map_err(|_| invalid("终端输入帧不是 Protobuf"))?
        .frame
        .ok_or_else(|| invalid("终端输入帧为空"))
}
fn invalid(message: impl Into<String>) -> StreamError {
    StreamError {
        code: StreamCode::InvalidArgument,
        message: message.into(),
    }
}
fn unavailable(message: impl Into<String>) -> StreamError {
    StreamError {
        code: StreamCode::Unavailable,
        message: message.into(),
    }
}
fn unexpected(step: &str) -> StreamError {
    unavailable(format!("原生 Runner 无法{step}"))
}
fn stream_fault(error: Fault) -> StreamError {
    let code = match error.code {
        CallCode::InvalidArgument => StreamCode::InvalidArgument,
        CallCode::NotFound => StreamCode::NotFound,
        CallCode::ResourceExhausted => StreamCode::ResourceExhausted,
        CallCode::Internal | CallCode::Cancelled => StreamCode::Internal,
        CallCode::Unavailable | CallCode::OutcomeUnknown => StreamCode::Unavailable,
    };
    StreamError {
        code,
        message: error.message,
    }
}
