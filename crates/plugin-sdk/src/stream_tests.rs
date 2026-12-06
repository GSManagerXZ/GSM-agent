use super::*;
use serde_json::json;
use std::{
    future::pending,
    sync::atomic::{AtomicUsize, Ordering::SeqCst},
};
use tokio::{
    io::DuplexStream,
    sync::{mpsc, oneshot},
    task::JoinHandle,
    time::{Duration, timeout},
};

const METHOD: StreamMethod = StreamMethod::TerminalAttach;
const DEADLINE: Duration = Duration::from_secs(5);

struct Fixture {
    host: mpsc::Sender<Result<HostFrame>>,
    replies: DuplexStream,
    worker: JoinHandle<Result<()>>,
}

impl Fixture {
    async fn start(extension: stream::Extension, hooks: Hooks) -> Result<Self> {
        let (host, reader) = mpsc::channel(MAX_ACTIVE_CALLS);
        let (writer, replies) = tokio::io::duplex(1024);
        let worker = tokio::spawn(serve_frames(
            reader,
            writer,
            "demo",
            "1.0.0",
            vec![],
            Some(vec![]),
            Some(extension),
            |call, ctx| async move {
                if call.action == "task" {
                    assert_eq!(
                        ctx.tasks.get("task-id").await.unwrap_err().code,
                        TaskErrorCode::NotFound
                    );
                }
                Ok(Object::new())
            },
            hooks,
        ));
        let mut fixture = Self {
            host,
            replies,
            worker,
        };
        fixture.send(hello(STREAM_PROTOCOL)).await?;
        assert!(
            matches!(fixture.recv().await?, WorkerFrame::Ready { streaming_methods, .. } if streaming_methods == [METHOD])
        );
        Ok(fixture)
    }

    async fn send(&self, frame: HostFrame) -> Result<()> {
        self.host.send(Ok(frame)).await?;
        Ok(())
    }

    async fn recv(&mut self) -> Result<WorkerFrame> {
        timeout(DEADLINE, read_frame(&mut self.replies))
            .await??
            .context("unexpected EOF")
    }

    async fn close(&mut self, id: u64, expected: Option<StreamCode>) -> Result<()> {
        let WorkerFrame::StreamClosed { stream_id, error } = self.recv().await? else {
            panic!("expected stream close for {id}")
        };
        assert_eq!(stream_id, id);
        assert_eq!(error.map(|error| error.code), expected);
        Ok(())
    }

    async fn call(&self, sequence: u64, action: &str) -> Result<()> {
        self.send(HostFrame::Call {
            sequence,
            request_id: "fixture".into(),
            action: action.into(),
            input: Object::new(),
            task_id: None,
            task_generation: None,
        })
        .await
    }

    async fn shutdown(self) -> Result<()> {
        self.send(HostFrame::Shutdown).await?;
        timeout(DEADLINE, self.worker).await???;
        Ok(())
    }
}

fn hello(stream_protocol: u32) -> HostFrame {
    HostFrame::Hello {
        ipc_major: IPC_MAJOR,
        task_protocol: TASK_PROTOCOL,
        stream_protocol,
        reload_protocol: 0,
        bridge_protocol: 0,
        task_progress_protocol: 0,
        task_cancel_protocol: 0,
    }
}

fn open(stream_id: u64, payload: Vec<u8>) -> HostFrame {
    HostFrame::StreamOpen {
        stream_id,
        method: METHOD,
        payload,
    }
}

fn input(stream_id: u64, payload: Vec<u8>) -> HostFrame {
    HostFrame::StreamInput { stream_id, payload }
}

fn poll(stream_id: u64) -> HostFrame {
    HostFrame::StreamPoll { stream_id }
}

fn cancel(stream_id: u64) -> HostFrame {
    HostFrame::StreamCancel { stream_id }
}

async fn echo(_: StreamMethod, mut payload: Vec<u8>, peer: StreamPeer) -> Result<(), StreamError> {
    let (mut inputs, mut output) = peer.split();
    let send = async {
        output.send(std::mem::take(&mut payload)).await?;
        output.send(vec![42]).await
    };
    let receive = async {
        assert_eq!(inputs.recv().await, Some(vec![7]));
        assert_eq!(inputs.recv().await, Some(vec![8]));
        Ok(())
    };
    tokio::try_join!(send, receive)?;
    Ok(())
}

#[test]
fn stream_wire_schema_and_legacy_omissions() -> Result<()> {
    assert_eq!(METHOD.path(), "/gsm.agent.v1.TerminalService/Attach");
    assert_eq!(
        serde_json::to_value(hello(STREAM_PROTOCOL))?,
        json!({ "type": "hello", "ipcMajor": IPC_MAJOR, "taskProtocol": TASK_PROTOCOL, "streamProtocol": 1 })
    );
    assert_eq!(
        serde_json::to_value(open(3, vec![0, 255]))?,
        json!({ "type":"streamOpen", "streamId":3, "method":"terminalAttach", "payload":[0,255] })
    );
    let closed = WorkerFrame::StreamClosed {
        stream_id: 3,
        error: Some(StreamError {
            code: StreamCode::ResourceExhausted,
            message: "limit".into(),
        }),
    };
    assert_eq!(
        serde_json::to_value(closed)?,
        json!({ "type":"streamClosed", "streamId":3, "error": { "code":"resourceExhausted", "message":"limit" } })
    );
    let old: HostFrame = serde_json::from_value(json!({ "type":"hello", "ipcMajor": IPC_MAJOR }))?;
    assert!(matches!(
        old,
        HostFrame::Hello {
            stream_protocol: 0,
            ..
        }
    ));
    let old: WorkerFrame = serde_json::from_value(
        json!({ "type":"ready", "ipcMajor": IPC_MAJOR, "pluginId":"demo", "version":"1.0.0", "actions":[] }),
    )?;
    assert!(
        matches!(old, WorkerFrame::Ready { ref streaming_methods, .. } if streaming_methods.is_empty())
    );
    assert!(serde_json::to_value(old)?.get("streamingMethods").is_none());
    Ok(())
}

#[tokio::test]
async fn stream_declaration_requires_matching_host_and_has_no_duplicates() -> Result<()> {
    for (protocol, methods, message) in [
        (0, vec![METHOD], "宿主流协议不兼容"),
        (STREAM_PROTOCOL + 1, vec![METHOD], "宿主流协议不兼容"),
        (STREAM_PROTOCOL, vec![METHOD, METHOD], "重复声明流方法"),
    ] {
        let (host, reader) = mpsc::channel(1);
        let (writer, mut replies) = tokio::io::duplex(1024);
        host.send(Ok(hello(protocol))).await?;
        let result = timeout(
            DEADLINE,
            serve_frames(
                reader,
                writer,
                "demo",
                "1.0.0",
                vec![],
                Some(vec![]),
                Some(stream::Extension::new(methods, echo)),
                |_, _| async { Ok(Object::new()) },
                Hooks::default().on_start(|| async { panic!("invalid handshake") }),
            ),
        )
        .await?;
        assert!(result.is_err());
        assert!(
            matches!(read_frame(&mut replies).await?, Some(WorkerFrame::StartupFailed { message: reported }) if reported.contains(message))
        );
    }
    Ok(())
}

#[tokio::test]
async fn credits_are_per_stream_and_slow_output_does_not_block_calls_or_input() -> Result<()> {
    let (received, mut acknowledgements) = mpsc::channel(2);
    let extension = stream::Extension::new(vec![METHOD], move |_, payload, peer| {
        let received = received.clone();
        async move {
            let (mut inputs, mut output) = peer.split();
            let id = payload[0];
            let send = async {
                output.send(payload).await?;
                output.send(vec![42]).await
            };
            let receive = async {
                assert_eq!(inputs.recv().await, Some(vec![id, 7]));
                assert_eq!(inputs.recv().await, Some(vec![id, 8]));
                received.send(id).await.unwrap();
                Ok(())
            };
            tokio::try_join!(send, receive)?;
            Ok(())
        }
    });
    let mut fixture = Fixture::start(extension, Hooks::default()).await?;
    // 先发尚未打开的流的 Poll，不会为将来的 Open 充值。
    fixture.send(poll(2)).await?;
    for id in [1, 2] {
        fixture.send(open(id, vec![id as u8])).await?;
        fixture.send(input(id, vec![id as u8, 7])).await?;
        fixture.send(input(id, vec![id as u8, 8])).await?;
    }
    let mut processed = Vec::new();
    for _ in 0..2 {
        processed.push(timeout(DEADLINE, acknowledgements.recv()).await?.unwrap());
    }
    processed.sort_unstable();
    assert_eq!(processed, [1, 2]);
    // 两个发送器均在等待信用时，一元及任务回执仍能往返。
    fixture.call(1, "old").await?;
    assert!(matches!(
        fixture.recv().await?,
        WorkerFrame::Result { sequence: 1, .. }
    ));
    fixture.call(2, "task").await?;
    let WorkerFrame::TaskRequest {
        sequence,
        request: TaskRequest::Get { task_id },
    } = fixture.recv().await?
    else {
        panic!("missing task request")
    };
    assert_eq!(task_id, "task-id");
    fixture
        .send(HostFrame::TaskReply {
            sequence,
            result: Err(TaskError {
                code: TaskErrorCode::NotFound,
                message: "fixture".into(),
            }),
        })
        .await?;
    assert!(matches!(
        fixture.recv().await?,
        WorkerFrame::Result { sequence: 2, .. }
    ));
    for (id, expected) in [(2, 2), (1, 1), (2, 42), (1, 42)] {
        fixture.send(poll(id)).await?;
        let WorkerFrame::StreamEvent { stream_id, payload } = fixture.recv().await? else {
            panic!("missing stream event for {id}");
        };
        assert_eq!((stream_id, payload), (id, vec![expected]));
        if expected != 42 {
            fixture.call(3, "old").await?;
            assert!(matches!(
                fixture.recv().await?,
                WorkerFrame::Result { sequence: 3, .. }
            ));
        }
        if id == 2 && expected == 42 {
            fixture.close(2, None).await?;
        }
    }
    fixture.close(1, None).await?;
    fixture.shutdown().await
}

#[tokio::test]
async fn limits_and_duplicate_polls_only_close_the_affected_stream() -> Result<()> {
    let extension = stream::Extension::new(vec![METHOD], |_, payload, peer| async move {
        let (inputs, mut output) = peer.split();
        match payload.as_slice() {
            [1] => output.send(vec![0; MAX_STREAM_PAYLOAD + 1]).await,
            [2] => output.send(vec![255; MAX_STREAM_PAYLOAD]).await,
            _ => {
                pending::<()>().await;
                drop((inputs, output));
                Ok(())
            }
        }
    });
    let mut fixture = Fixture::start(extension, Hooks::default()).await?;
    for id in 1..=MAX_STREAMS as u64 {
        fixture.send(open(id, vec![])).await?;
    }
    let excess = MAX_STREAMS as u64 + 1;
    fixture.send(open(excess, vec![])).await?;
    fixture
        .close(excess, Some(StreamCode::ResourceExhausted))
        .await?;
    fixture.send(poll(1)).await?;
    fixture.send(poll(1)).await?;
    fixture.close(1, Some(StreamCode::InvalidArgument)).await?;
    fixture.send(cancel(1)).await?;
    fixture
        .send(input(1, vec![0; MAX_STREAM_PAYLOAD + 1]))
        .await?;
    fixture.send(poll(1)).await?;
    for _ in 0..=16 {
        fixture.send(input(2, vec![0])).await?;
    }
    fixture
        .close(2, Some(StreamCode::ResourceExhausted))
        .await?;
    fixture
        .send(input(3, vec![0; MAX_STREAM_PAYLOAD + 1]))
        .await?;
    fixture
        .close(3, Some(StreamCode::ResourceExhausted))
        .await?;
    fixture
        .send(open(excess + 1, vec![0; MAX_STREAM_PAYLOAD + 1]))
        .await?;
    fixture
        .close(excess + 1, Some(StreamCode::ResourceExhausted))
        .await?;
    fixture.send(open(excess + 2, vec![1])).await?;
    fixture
        .close(excess + 2, Some(StreamCode::ResourceExhausted))
        .await?;
    fixture.send(open(excess + 3, vec![2])).await?;
    fixture.send(poll(excess + 3)).await?;
    assert!(
        matches!(fixture.recv().await?, WorkerFrame::StreamEvent { stream_id, payload } if stream_id == excess + 3 && payload == vec![255; MAX_STREAM_PAYLOAD])
    );
    fixture.close(excess + 3, None).await?;
    fixture.send(cancel(4)).await?;
    fixture.close(4, None).await?;
    fixture.call(5, "old").await?;
    assert!(matches!(
        fixture.recv().await?,
        WorkerFrame::Result { sequence: 5, .. }
    ));
    fixture.shutdown().await
}

struct Guard(Arc<AtomicUsize>);
impl Drop for Guard {
    fn drop(&mut self) {
        self.0.fetch_add(1, SeqCst);
    }
}

#[tokio::test]
async fn cancel_shutdown_disconnect_and_duplicate_open_drop_stream_handlers() -> Result<()> {
    for exit in ["shutdown", "eof", "duplicate", "decode", "write"] {
        let drops = Arc::new(AtomicUsize::new(0));
        let (started, mut starts) = mpsc::channel(2);
        let hook_drops = drops.clone();
        let handler_drops = drops.clone();
        let (stopped, mut stop) = oneshot::channel();
        let hooks = Hooks::default().on_stop(move || async move {
            assert_eq!(hook_drops.load(SeqCst), 2);
            let _ = stopped.send(());
            Ok(())
        });
        let extension = stream::Extension::new(vec![METHOD], move |_, _, peer| {
            let guard = Guard(handler_drops.clone());
            let started = started.clone();
            async move {
                let (_input, mut output) = peer.split();
                started.send(()).await.unwrap();
                output.send(vec![1]).await?;
                drop(guard);
                Ok(())
            }
        });
        let mut fixture = Fixture::start(extension, hooks).await?;
        fixture.send(open(1, vec![])).await?;
        fixture.send(open(2, vec![])).await?;
        for _ in 0..2 {
            assert!(timeout(DEADLINE, starts.recv()).await?.is_some());
        }
        fixture.send(cancel(1)).await?;
        fixture.close(1, None).await?;
        assert_eq!(drops.load(SeqCst), 1);
        if exit == "shutdown" {
            fixture.shutdown().await?;
            stop.await?;
        } else {
            let Fixture {
                host,
                replies,
                worker,
            } = fixture;
            match exit {
                "duplicate" => host.send(Ok(open(1, vec![]))).await?,
                "decode" => host.send(Err(anyhow::anyhow!("decode error"))).await?,
                "write" => {
                    drop(replies);
                    host.send(Ok(poll(2))).await?;
                }
                _ => {}
            }
            // 对错误路径保持 reader 活跃，避免 EOF 与写错误竞争。
            let host = (exit != "eof").then_some(host);
            let result = timeout(DEADLINE, worker).await??;
            assert_eq!(result.is_err(), exit != "eof");
            if exit == "duplicate" {
                assert!(result.unwrap_err().to_string().contains("严格递增"));
            }
            drop(host);
            assert!(matches!(
                stop.try_recv(),
                Err(oneshot::error::TryRecvError::Closed)
            ));
        }
        assert_eq!(drops.load(SeqCst), 2);
    }
    Ok(())
}
