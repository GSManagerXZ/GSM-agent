mod capture;
mod control;
mod journal;
mod startup;

pub(crate) use control::write_input;
pub(crate) use startup::Startup;

use crate::reconcile::{Service, TerminalTarget};
use gsm_node_api::proto::{
    self, terminal_event::Frame as Event, terminal_request::Frame as Client,
};
use gsm_plugin_sdk::{MAX_STREAM_PAYLOAD, StreamCode, StreamError, StreamOutput, StreamPeer};
use journal::{Journal, Record};
use prost::Message;
use std::{io, time::Duration};
use tokio::{sync::mpsc, time::sleep};
use uuid::Uuid;

const POLL: Duration = Duration::from_millis(125);

#[derive(Clone, Copy)]
struct Run {
    instance: Uuid,
    id: Uuid,
}

pub(crate) fn purge_instance(
    root: &std::path::Path,
    instance: Uuid,
    runs: &std::collections::BTreeSet<Uuid>,
) -> io::Result<usize> {
    let prefix = format!("{instance}-");
    for item in std::fs::read_dir(root)? {
        let name = item?.file_name();
        if let Some(suffix) = name.to_str().and_then(|name| name.strip_prefix(&prefix)) {
            let id = Uuid::parse_str(suffix)
                .ok()
                .filter(|id| id.to_string() == suffix);
            if id.is_none_or(|id| !runs.contains(&id)) {
                return Err(io::Error::other("发现没有原运行记录的终端目录，已保留"));
            }
        }
    }
    let mut removed = 0;
    for run in runs {
        match Journal::new(root, instance, *run).purge() {
            Ok(true) => removed += 1,
            Ok(false) => (),
            Err(e) => {
                return Err(io::Error::other(format!(
                    "已清理 {removed} 个终端目录；代次 {run} 待核查：{e}"
                )));
            }
        }
    }
    Ok(removed)
}

pub(crate) async fn serve(
    service: &Service,
    first: Vec<u8>,
    peer: StreamPeer,
) -> Result<(), StreamError> {
    let (run, reference, cursor) = opening(&first)?;
    let target = service
        .terminal_target(run.instance, run.id)
        .await
        .map_err(|error| error.into_stream())?;
    let journal = Journal::new(service.terminal_dir(), run.instance, run.id);
    // 在发布 Attached、打开 Engine 流前拒绝超前的游标。
    let initial = page(&journal, cursor).await?;
    let (incoming, outgoing) = peer.split();
    let (acks, buffered_acks) = mpsc::channel(1);
    tokio::select! {
        result = output(&journal, reference, cursor, initial, outgoing, buffered_acks) => result,
        result = control::serve(service, run, &target, &journal, incoming, acks) => result,
        result = capture::serve(service, run, &target, &journal) => result,
    }
}

fn opening(bytes: &[u8]) -> Result<(Run, proto::RunRef, u64), StreamError> {
    let Client::Open(open) = decode(bytes)? else {
        return Err(invalid("Docker 终端首帧必须是 Open"));
    };
    let reference = open.run.ok_or_else(|| invalid("Docker 终端缺少运行标识"))?;
    let (_, instance) = reference
        .instance_id
        .split_once(':')
        .filter(|(provider, _)| *provider == crate::PLUGIN_ID)
        .ok_or_else(|| invalid("运行标识不属于 Docker 插件"))?;
    let run = Run {
        instance: uuid(instance)?,
        id: uuid(&reference.run_id)?,
    };
    Ok((run, reference, open.after_seq.unwrap_or(0)))
}

fn uuid(value: &str) -> Result<Uuid, StreamError> {
    Uuid::parse_str(value)
        .ok()
        .filter(|id| !id.is_nil())
        .ok_or_else(|| invalid("Docker 终端运行标识不是有效的 UUID"))
}

fn decode(bytes: &[u8]) -> Result<Client, StreamError> {
    if bytes.len() > MAX_STREAM_PAYLOAD {
        return Err(invalid("Docker 终端输入帧超出大小上限"));
    }
    proto::TerminalRequest::decode(bytes)
        .ok()
        .and_then(|frame| frame.frame)
        .ok_or_else(|| invalid("Docker 终端输入帧不是有效的 Protobuf"))
}

async fn output(
    journal: &Journal,
    reference: proto::RunRef,
    mut cursor: u64,
    mut batch: Vec<Record>,
    mut outgoing: StreamOutput,
    mut acks: mpsc::Receiver<Event>,
) -> Result<(), StreamError> {
    send(&mut outgoing, Event::Attached(reference)).await?;
    loop {
        let idle = batch.is_empty();
        for record in batch {
            if let Ok(ack) = acks.try_recv() {
                send(&mut outgoing, ack).await?;
            }
            let (event, advances_to) = match record {
                Record::Gap(first_available_seq) => (
                    Event::Gap(proto::HistoryGap {
                        first_available_seq,
                    }),
                    first_available_seq - 1,
                ),
                Record::Output(seq, data) => (Event::Output(proto::Output { seq, data }), seq),
                Record::Exit(exit_code) => {
                    send(&mut outgoing, Event::Exited(proto::RunExit { exit_code })).await?;
                    return Ok(());
                }
            };
            send(&mut outgoing, event).await?;
            cursor = advances_to;
        }
        let reading = async {
            if idle {
                sleep(POLL).await;
            }
            page(journal, cursor).await
        };
        tokio::pin!(reading);
        batch = loop {
            tokio::select! {
                result = &mut reading => break result?,
                Some(ack) = acks.recv() => send(&mut outgoing, ack).await?,
            }
        };
    }
}

async fn send(outgoing: &mut StreamOutput, frame: Event) -> Result<(), StreamError> {
    outgoing
        .send(proto::TerminalEvent { frame: Some(frame) }.encode_to_vec())
        .await
}

async fn page(journal: &Journal, cursor: u64) -> Result<Vec<Record>, StreamError> {
    let journal = journal.clone();
    disk(move || journal.page(cursor)).await
}

async fn disk<T: Send + 'static>(
    op: impl FnOnce() -> io::Result<T> + Send + 'static,
) -> Result<T, StreamError> {
    tokio::task::spawn_blocking(op)
        .await
        .map_err(|error| unavailable(format!("终端留存工作异常：{error}")))?
        .map_err(|error| {
            if error.kind() == io::ErrorKind::InvalidInput {
                invalid(error.to_string())
            } else {
                unavailable(format!("Docker 终端留存不可用：{error}"))
            }
        })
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

#[cfg(test)]
mod tests {
    use super::*;

    fn open(instance_id: String, run_id: Uuid) -> Vec<u8> {
        proto::TerminalRequest {
            frame: Some(Client::Open(proto::Subscription {
                run: Some(proto::RunRef {
                    instance_id,
                    run_id: run_id.to_string(),
                }),
                after_seq: Some(42),
            })),
        }
        .encode_to_vec()
    }

    #[test]
    fn opening_requires_docker_provider_and_exact_nonzero_run() {
        let instance = Uuid::new_v4();
        let run_id = Uuid::new_v4();
        let instance_ref = format!("{}:{instance}", crate::PLUGIN_ID);
        let (run, reference, cursor) = opening(&open(instance_ref.clone(), run_id)).unwrap();
        assert_eq!((run.instance, run.id, cursor), (instance, run_id, 42));
        assert_eq!(reference.instance_id, instance_ref);
        assert!(opening(&open(format!("terminal.pty:{instance}"), run_id)).is_err());
        assert!(opening(&open(instance_ref, Uuid::nil())).is_err());
        assert!(opening(&open(format!("{}:../../other", crate::PLUGIN_ID), run_id)).is_err());
    }
}
