use super::AgentApi;
use crate::{lifecycle::StreamRouteError, store::valid_identifier, worker::stream};
use gsm_node_api::{Terminal, TerminalEvents, proto};
use gsm_plugin_sdk::{MAX_STREAM_PAYLOAD, StreamCode, StreamError, StreamMethod};
use prost::Message;
use std::{future::pending, time::Duration};
use tokio::{sync::mpsc, time::timeout};
use tokio_stream::wrappers::ReceiverStream;
use tonic::{Status, Streaming};

const OPEN_TIMEOUT: Duration = Duration::from_secs(8);
const INPUT_LIMIT: usize = 16 * 1024;

#[tonic::async_trait]
impl Terminal for AgentApi {
    async fn attach(
        &self,
        mut inbound: Streaming<proto::TerminalRequest>,
    ) -> Result<TerminalEvents, Status> {
        let request = timeout(OPEN_TIMEOUT, inbound.message())
            .await
            .map_err(|_| Status::deadline_exceeded("等待终端 open 首帧超时"))??
            .ok_or_else(|| Status::invalid_argument("终端流缺少 open 首帧"))?;
        let (provider, run) = subscription(&request)?;
        let opened = self
            .runtime
            .open_stream(
                provider,
                StreamMethod::TerminalAttach,
                request.encode_to_vec(),
            )
            .map_err(|error| match error {
                StreamRouteError::Unsupported => Status::unimplemented("节点没有就绪的终端插件"),
                StreamRouteError::UnknownProvider => {
                    Status::not_found("终端运行标识的提供方不存在")
                }
                StreamRouteError::Worker(error) => status(error),
            })?;
        let (controls, mut events, attached) = timeout(OPEN_TIMEOUT, async {
            let (controls, mut events) = opened.split().await.map_err(status)?;
            let attached = events.next().await.map_err(status)?
                .ok_or_else(|| Status::unavailable("Worker 未确认附着"))?;
            let attached = decode(&attached)?;
            if !matches!(attached.frame.as_ref(), Some(proto::terminal_event::Frame::Attached(actual)) if actual == run) {
                return Err(Status::internal("Worker 附着回执与请求运行标识不一致"));
            }
            Ok::<_, Status>((controls, events, attached))
        }).await.map_err(|_| Status::deadline_exceeded("等待原终端附着确认超时"))??;

        let (tx, rx) = mpsc::channel(2);
        tx.try_send(Ok(attached))
            .map_err(|_| Status::internal("无法发送附着回执"))?;
        tokio::spawn(async move {
            let result = tokio::select! {
                _ = tx.closed() => Ok(()),
                result = pipe_input(&mut inbound, &controls) => result,
                result = pipe_output(&mut events, &tx) => result,
            };
            drop(events);
            if let Err(error) = result {
                let _ = tx.send(Err(error)).await;
            }
        });
        Ok(Box::pin(ReceiverStream::new(rx)))
    }
}

fn subscription(request: &proto::TerminalRequest) -> Result<(&str, &proto::RunRef), Status> {
    let Some(proto::terminal_request::Frame::Open(open)) = &request.frame else {
        return Err(Status::invalid_argument("终端流首帧必须是 open"));
    };
    let run = open
        .run
        .as_ref()
        .ok_or_else(|| Status::invalid_argument("缺少终端运行标识"))?;
    let (provider, instance) = run
        .instance_id
        .split_once(':')
        .filter(|(provider, instance)| valid_identifier(provider) && valid_identifier(instance))
        .ok_or_else(|| Status::invalid_argument("实例标识必须绑定一个终端提供方"))?;
    if !valid_identifier(&run.run_id) || instance.is_empty() {
        return Err(Status::invalid_argument("无效的终端运行标识"));
    }
    Ok((provider, run))
}

fn check_control(request: &proto::TerminalRequest) -> Result<(), Status> {
    use proto::terminal_request::Frame;
    match request.frame.as_ref() {
        Some(Frame::Input(input))
            if input.id != 0 && (1..=INPUT_LIMIT).contains(&input.data.len()) =>
        {
            Ok(())
        }
        Some(Frame::Resize(resize)) if resize.id != 0 => Ok(()),
        Some(Frame::Open(_)) => Err(Status::invalid_argument("流已绑定运行，不能第二次 open")),
        _ => Err(Status::invalid_argument(
            "终端控制帧为空、输入超限或未提供有效编号",
        )),
    }
}

async fn pipe_input(
    inbound: &mut Streaming<proto::TerminalRequest>,
    controls: &stream::Input,
) -> Result<(), Status> {
    while let Some(request) = inbound.message().await? {
        check_control(&request)?;
        controls
            .send(request.encode_to_vec())
            .await
            .map_err(status)?;
    }
    // 对方半关闭输入后仍可接收输出；这不是终端 EOF。
    pending().await
}

async fn pipe_output(
    events: &mut stream::Output,
    tx: &mpsc::Sender<Result<proto::TerminalEvent, Status>>,
) -> Result<(), Status> {
    while let Ok(slot) = tx.reserve().await {
        let Some(payload) = events.next().await.map_err(status)? else {
            return Ok(());
        };
        let event = decode(&payload)?;
        if matches!(event.frame, Some(proto::terminal_event::Frame::Attached(_))) {
            return Err(Status::internal("Worker 重复发送 attached 回执"));
        }
        slot.send(Ok(event));
    }
    Ok(())
}

fn decode(payload: &[u8]) -> Result<proto::TerminalEvent, Status> {
    if payload.len() > MAX_STREAM_PAYLOAD {
        return Err(Status::internal("终端事件越过帧上限"));
    }
    let event = proto::TerminalEvent::decode(payload)
        .map_err(|_| Status::internal("Worker 返回了无效的终端事件"))?;
    if event.frame.is_none() {
        return Err(Status::internal("Worker 返回了空终端事件"));
    }
    Ok(event)
}

fn status(error: StreamError) -> Status {
    match error.code {
        StreamCode::InvalidArgument => Status::invalid_argument(error.message),
        StreamCode::NotFound => Status::not_found(error.message),
        StreamCode::Unavailable => Status::unavailable(error.message),
        StreamCode::ResourceExhausted => Status::resource_exhausted(error.message),
        StreamCode::Internal => Status::internal(error.message),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proto::terminal_request::Frame;

    #[test]
    fn open_binds_a_provider_and_the_entire_run_ref() {
        let request = |instance: &str| proto::TerminalRequest {
            frame: Some(Frame::Open(proto::Subscription {
                run: Some(proto::RunRef {
                    instance_id: instance.into(),
                    run_id: "run-1".into(),
                }),
                after_seq: Some(12),
            })),
        };
        let actual = request("terminal.pty:instance-1");
        let (provider, run) = subscription(&actual).unwrap();
        assert_eq!(provider, "terminal.pty");
        assert_eq!(run.run_id, "run-1");
        assert!(subscription(&request("bare-instance")).is_err());
        assert!(subscription(&request("terminal.pty:..")).is_err());
        assert!(check_control(&actual).is_err());
    }

    #[test]
    fn input_budget_does_not_change_data_or_resize_results() {
        let frame = |n| proto::TerminalRequest {
            frame: Some(Frame::Input(proto::Input {
                id: 1,
                data: vec![0x1b; n],
            })),
        };
        assert!(check_control(&frame(INPUT_LIMIT)).is_ok());
        assert!(check_control(&frame(INPUT_LIMIT + 1)).is_err());
        let resize = proto::TerminalRequest {
            frame: Some(Frame::Resize(proto::Resize {
                id: 2,
                cols: 0,
                rows: 0,
            })),
        };
        assert!(check_control(&resize).is_ok());
    }
}
