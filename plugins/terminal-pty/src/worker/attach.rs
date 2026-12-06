mod history;

use super::{
    actions,
    link::{Failure, Link},
};
use crate::model::{MAX_COLS, MAX_ROWS, Request, Response, RunRef};
use gsm_node_api::proto::{
    self, terminal_event::Frame as Event, terminal_request::Frame as Client,
};
use gsm_plugin_sdk::{MAX_STREAM_PAYLOAD, StreamCode, StreamError, StreamOutput, StreamPeer};
use prost::Message;
use std::time::Duration;
use tokio::{
    sync::mpsc,
    time::{MissedTickBehavior, interval, sleep},
};
use uuid::Uuid;

const READ_BUDGET: usize = 32 * 1024;
const MAX_INPUT_BYTES: usize = 32 * 1024;
const READ_INTERVAL: Duration = Duration::from_millis(70);
const KEEPALIVE_INTERVAL: Duration = Duration::from_secs(3);

pub(super) async fn serve(
    link: &Link,
    first: Vec<u8>,
    peer: StreamPeer,
) -> Result<(), StreamError> {
    let (run, cursor) = opening(&first).map_err(Failure::into_stream)?;
    let subscription = Subscription {
        link: link.clone(),
        run,
        id: Uuid::new_v4(),
    };
    let starting = subscription
        .subscribe(cursor)
        .await
        .map_err(Failure::into_stream)?;
    let (incoming, mut outgoing) = peer.split();
    let (acks, buffered_acks) = mpsc::channel(1);

    // 单一写入者持有 send 到完成；控制和租约不等待输出 credit，回执邮箱也有界。
    let result = tokio::select! {
        result = output(&subscription, &mut outgoing, buffered_acks, starting, cursor) => result,
        result = control(&subscription, incoming, acks) => result,
        result = keepalive(&subscription) => result,
    };
    // SDK 取消会丢弃整个处理器，此时 Drop 回收；正常闭合在此主动通知。
    subscription.close().await;
    result
}

fn opening(payload: &[u8]) -> Result<(RunRef, u64), Failure> {
    let Client::Open(open) = client_frame(payload)? else {
        return Err(Failure::invalid("终端首帧必须是 Open"));
    };
    let target = open
        .run
        .ok_or_else(|| Failure::invalid("终端 Open 缺少运行标识"))?;
    Ok((
        actions::parse_ref(target.instance_id, &target.run_id)?,
        open.after_seq.unwrap_or(0),
    ))
}

fn client_frame(payload: &[u8]) -> Result<Client, Failure> {
    if payload.len() > MAX_STREAM_PAYLOAD {
        return Err(Failure::invalid("终端输入帧超出大小上限"));
    }
    proto::TerminalRequest::decode(payload)
        .map_err(|_| Failure::invalid("终端输入帧不是有效的 Protobuf"))?
        .frame
        .ok_or_else(|| Failure::invalid("终端输入帧缺少内容"))
}

struct Subscription {
    link: Link,
    run: RunRef,
    id: Uuid,
}

impl Subscription {
    async fn subscribe(&self, cursor: u64) -> Result<history::Batch, Failure> {
        let response = self
            .link
            .request(Request::Subscribe {
                request_id: Uuid::new_v4(),
                run: self.run.clone(),
                subscription_id: self.id,
                after_seq: cursor,
            })
            .await?;
        match response {
            Response::Subscribed {
                subscription_id,
                run,
                first_available_seq,
                next_seq,
                gap,
                ..
            } if subscription_id == self.id && run == self.run => {
                history::Batch::window(cursor, first_available_seq, next_seq, gap)
            }
            _ => Err(Failure::unexpected("附着精确运行代次")),
        }
    }

    async fn read(&self, cursor: u64) -> Result<history::Batch, Failure> {
        let response = self
            .link
            .request(Request::Attach {
                request_id: Uuid::new_v4(),
                run: self.run.clone(),
                subscription_id: self.id,
                after_seq: cursor,
                max_bytes: READ_BUDGET,
            })
            .await?;
        match response {
            Response::Output {
                run,
                first_available_seq,
                next_seq,
                gap,
                chunks,
                exited,
                ..
            } if run == self.run => {
                history::Batch::new(cursor, first_available_seq, next_seq, gap, chunks, exited)
            }
            _ => Err(Failure::unexpected("读取原运行的终端输出")),
        }
    }

    async fn close(mut self) {
        if detach(&self.link, &self.run, self.id).await.is_ok() {
            self.id = Uuid::nil();
        }
    }
}

impl Drop for Subscription {
    fn drop(&mut self) {
        if self.id.is_nil() {
            return;
        }
        let Some(runtime) = tokio::runtime::Handle::try_current().ok() else {
            return;
        };
        let (link, run, id) = (self.link.clone(), self.run.clone(), self.id);
        // 强停时 Worker 无法运行析构；Runner 独立租约仍会释放，不发送 EOF 或 stop。
        runtime.spawn(async move {
            let _ = detach(&link, &run, id).await;
        });
    }
}

async fn detach(link: &Link, run: &RunRef, id: Uuid) -> Result<(), Failure> {
    match link
        .request(Request::Detach {
            request_id: Uuid::new_v4(),
            run: run.clone(),
            subscription_id: id,
        })
        .await?
    {
        Response::Ok { .. } => Ok(()),
        _ => Err(Failure::unexpected("退订终端")),
    }
}

async fn keepalive(subscription: &Subscription) -> Result<(), StreamError> {
    let mut ticks = interval(KEEPALIVE_INTERVAL);
    ticks.set_missed_tick_behavior(MissedTickBehavior::Delay);
    ticks.tick().await;
    loop {
        ticks.tick().await;
        let response = subscription
            .link
            .request(Request::KeepAlive {
                request_id: Uuid::new_v4(),
                run: subscription.run.clone(),
                subscription_id: subscription.id,
            })
            .await
            .map_err(Failure::into_stream)?;
        if !matches!(response, Response::Ok { .. }) {
            return Err(Failure::unexpected("更新终端订阅租约").into_stream());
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
            instance_id: subscription.run.instance_id.clone(),
            run_id: subscription.run.run_id.to_string(),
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
            if let Some(after) = advances_to {
                cursor = after;
            }
            if terminal {
                return Ok(());
            }
            continue;
        }
        // 读取只有一个有界批次在本地，而某次实际 send 始终在同一 future 中等待完成。
        let should_wait = cursor >= batch.last_seq();
        batch = {
            let reading = async {
                if should_wait {
                    sleep(READ_INTERVAL).await;
                }
                subscription
                    .read(cursor)
                    .await
                    .map_err(Failure::into_stream)
            };
            tokio::pin!(reading);
            loop {
                tokio::select! {
                    result = &mut reading => break result?,
                    Some(ack) = acks.recv() => send(outgoing, ack).await?,
                }
            }
        };
    }
}

async fn send(outgoing: &mut StreamOutput, frame: Event) -> Result<(), StreamError> {
    outgoing
        .send(proto::TerminalEvent { frame: Some(frame) }.encode_to_vec())
        .await
}

async fn control(
    subscription: &Subscription,
    mut incoming: mpsc::Receiver<Vec<u8>>,
    acks: mpsc::Sender<Event>,
) -> Result<(), StreamError> {
    // 客户端 ID 只负责回执相关；每次实际派发另分独立 ID，按流内提交顺序执行。
    while let Some(frame) = incoming.recv().await {
        let frame = client_frame(&frame).map_err(Failure::into_stream)?;
        let id = match &frame {
            Client::Open(_) => {
                return Err(Failure::invalid("终端流不能重复 Open 或切换运行").into_stream());
            }
            Client::Input(frame) => frame.id,
            Client::Resize(frame) => frame.id,
        };
        if id == 0 {
            return Err(Failure::invalid("终端控制 ID 必须非零").into_stream());
        }
        // 先取得有界回执槽，再送可能有副作用的请求。
        let permit = acks.reserve().await.map_err(|_| stream_closed())?;
        let event = match frame {
            Client::Input(frame) => input(subscription, frame).await,
            Client::Resize(frame) => resize(subscription, frame).await,
            Client::Open(_) => unreachable!(),
        }
        .map_err(Failure::into_stream)?;
        permit.send(event);
    }
    Ok(())
}

async fn input(subscription: &Subscription, frame: proto::Input) -> Result<Event, Failure> {
    let size = frame.data.len();
    if size == 0 || size > MAX_INPUT_BYTES {
        return Err(Failure::invalid("终端输入字节数超出支持范围"));
    }
    let input_id = Uuid::new_v4();
    let reply = subscription
        .link
        .request(Request::Input {
            request_id: input_id,
            run: subscription.run.clone(),
            subscription_id: subscription.id,
            input_id,
            bytes: frame.data,
        })
        .await?;
    match reply {
        Response::InputAccepted {
            input_id: confirmed,
            accepted_bytes,
            ..
        } if confirmed == input_id && accepted_bytes == size => {
            Ok(Event::AcceptedInputId(frame.id))
        }
        _ => Err(Failure::unknown("输入是否被完整接收无法确认；不会重新发送")),
    }
}

async fn resize(subscription: &Subscription, frame: proto::Resize) -> Result<Event, Failure> {
    let (applied, cols, rows, error) = if !(1..=u32::from(MAX_COLS)).contains(&frame.cols)
        || !(1..=u32::from(MAX_ROWS)).contains(&frame.rows)
    {
        let info = actions::fetch(&subscription.link, &subscription.run).await?;
        (false, info.cols, info.rows, "终端尺寸超出支持范围".into())
    } else {
        match subscription
            .link
            .request(Request::Resize {
                request_id: Uuid::new_v4(),
                run: subscription.run.clone(),
                subscription_id: subscription.id,
                cols: frame.cols as u16,
                rows: frame.rows as u16,
            })
            .await?
        {
            Response::Resized {
                applied,
                cols,
                rows,
                error,
                ..
            } => (applied, cols, rows, error.unwrap_or_default()),
            _ => return Err(Failure::unknown("未确认原运行的窗口调整结果；不会重新发送")),
        }
    };
    Ok(Event::Resized(proto::Resized {
        id: frame.id,
        applied,
        cols: cols.into(),
        rows: rows.into(),
        error,
    }))
}

fn stream_closed() -> StreamError {
    StreamError {
        code: StreamCode::Unavailable,
        message: "终端输出已关闭，未派发后续控制帧".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opening_decodes_only_first_open_and_preserves_exact_target() {
        let id = Uuid::new_v4();
        let open = proto::TerminalRequest {
            frame: Some(Client::Open(proto::Subscription {
                run: Some(proto::RunRef {
                    instance_id: "terminal.pty:example".into(),
                    run_id: id.to_string(),
                }),
                after_seq: Some(42),
            })),
        }
        .encode_to_vec();
        let (target, cursor) = opening(&open).unwrap();
        assert_eq!(
            (target.instance_id.as_str(), target.run_id, cursor),
            ("terminal.pty:example", id, 42)
        );
        let bad = proto::TerminalRequest {
            frame: Some(Client::Input(proto::Input {
                id: 42,
                data: vec![7],
            })),
        }
        .encode_to_vec();
        assert!(opening(&bad).is_err());
    }
}
