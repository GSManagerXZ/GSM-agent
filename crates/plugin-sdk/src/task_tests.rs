use super::*;
use serde_json::json;
use tokio::time::{Duration, timeout};

#[test]
fn legacy_frames_default_and_omit_task_fields() -> Result<()> {
    let hello = json!({"type":"hello", "ipcMajor": IPC_MAJOR});
    let call = json!({"type":"call", "sequence":1, "requestId":"r", "action":"old", "input":{}});
    let ready = json!({"type":"ready", "ipcMajor":IPC_MAJOR, "pluginId":"demo", "version":"1.0.0", "actions":[]});
    for value in [hello, call] {
        let frame: HostFrame = serde_json::from_value(value.clone())?;
        assert_eq!(serde_json::to_value(frame)?, value);
    }
    let frame: WorkerFrame = serde_json::from_value(ready.clone())?;
    assert_eq!(serde_json::to_value(frame)?, ready);
    Ok(())
}

#[tokio::test]
async fn task_entry_rejects_unsupported_host_before_start_hook() -> Result<()> {
    for task_protocol in [0, TASK_PROTOCOL + 1] {
        let (host, reader) = tokio::sync::mpsc::channel(1);
        let (writer, mut replies) = tokio::io::duplex(1024);
        host.send(Ok(HostFrame::Hello {
            ipc_major: IPC_MAJOR,
            task_protocol,
            stream_protocol: 0,
            reload_protocol: 0,
            bridge_protocol: 0,
            task_progress_protocol: 0,
            task_cancel_protocol: 0,
        }))
        .await?;
        let result = serve_frames(
            reader,
            writer,
            "demo",
            "1.0.0",
            vec![],
            Some(vec![]),
            None,
            |_, _| async { Ok(Object::new()) },
            Hooks::default().on_start(|| async { panic!("startup should not run") }),
        )
        .await;
        assert!(result.is_err());
        assert!(
            matches!(read_frame(&mut replies).await?, Some(WorkerFrame::StartupFailed { message }) if message.contains("任务协议不兼容"))
        );
        assert!(read_frame::<_, WorkerFrame>(&mut replies).await?.is_none());
    }
    Ok(())
}

#[tokio::test]
async fn task_progress_is_optional_and_requires_actual_task_dispatch() -> Result<()> {
    for protocol in [0, TASK_PROGRESS_PROTOCOL] {
        timeout(Duration::from_secs(5), async {
            let (host, reader) = tokio::sync::mpsc::channel(8);
            let (writer, mut replies) = tokio::io::duplex(4096);
            let report = TaskProgress { phase: "downloading".into(), bytes_transferred: 3, total_bytes: Some(8), bytes_per_second: None };
            let serving = tokio::spawn(serve_frames(
                reader, writer, "demo", "1.0.0", vec![action("read"), action("work")], Some(vec!["work".into()]), None,
                move |call, ctx| {
                    let report = report.clone();
                    async move {
                        assert_eq!(ctx.is_running_task(), call.action == "work");
                        if ctx.is_running_task() && protocol == TASK_PROGRESS_PROTOCOL {
                            assert_eq!(ctx.tasks.report_progress("other", report.clone()).await.unwrap_err().code, TaskErrorCode::InvalidArgument);
                            ctx.tasks.report_progress("t", report).await.unwrap();
                            // 保持任务在运行，直到夹具观察到报告并关闭连接。
                            std::future::pending::<()>().await;
                        } else {
                            assert_eq!(ctx.tasks.report_progress("t", report).await.unwrap_err().code, TaskErrorCode::FailedPrecondition);
                        }
                        Ok(Object::new())
                    }
                }, Hooks::default(),
            ));
            host.send(Ok(HostFrame::Hello { ipc_major: IPC_MAJOR, task_protocol: TASK_PROTOCOL,
                stream_protocol: 0, reload_protocol: 0, bridge_protocol: 0, task_progress_protocol: protocol, task_cancel_protocol: 0 })).await?;
            assert!(matches!(read_frame(&mut replies).await?, Some(WorkerFrame::Ready { task_progress_protocol, .. }) if task_progress_protocol == protocol));
            for (sequence, action, task_id) in [(1, "read", None), (2, "work", Some("t".into()))] {
                host.send(Ok(HostFrame::Call { sequence, request_id: "req".into(), action: action.into(), input: Object::new(), task_id, task_generation: None })).await?;
                let frame: WorkerFrame = read_frame(&mut replies).await?.expect("reply or report");
                if sequence == 2 && protocol == TASK_PROGRESS_PROTOCOL {
                    assert_eq!(serde_json::to_value(frame)?, json!({"type":"taskProgress","taskId":"t","progress":{"phase":"downloading","bytesTransferred":3,"totalBytes":8}}));
                } else {
                    assert!(matches!(frame, WorkerFrame::Result { sequence: id, .. } if id == sequence));
                }
            }
            host.send(Ok(HostFrame::Shutdown)).await?;
            serving.await??;
            Ok::<(), anyhow::Error>(())
        }).await??;
    }
    Ok(())
}

fn action(name: &str) -> Action {
    Action {
        name: name.into(),
        input_schema: Object::new(),
        output_schema: Object::new(),
    }
}

fn snapshot() -> TaskSnapshot {
    TaskSnapshot {
        task_id: "t-1".into(),
        plugin_id: "demo".into(),
        action: "work".into(),
        request_id: "r-1".into(),
        state: TaskState::Queued,
        created_at_ms: 1,
        updated_at_ms: 1,
        plugin_version: "1.0.0".into(),
        generation: None,
        output: None,
        error: None,
        cancellation_requested: None,
    }
}

#[tokio::test]
async fn tasks_roundtrip_from_sync_handler_and_dispatch_with_task_id() -> Result<()> {
    timeout(Duration::from_secs(5), async {
        let (host, reader) = tokio::sync::mpsc::channel(8);
        let (writer, mut replies) = tokio::io::duplex(1024);
        let serving = tokio::spawn(serve_frames(
            reader, writer, "demo", "1.0.0", vec![action("manage"), action("work")], Some(vec!["work".into()]), None,
            |call, ctx| async move {
                if call.action == "work" {
                    assert_eq!(ctx.task_id.as_deref(), Some("t-1"));
                } else {
                    assert!(ctx.task_id.is_none());
                    let submitted = ctx.tasks.submit("work", "r-1", call.input).await.unwrap();
                    let (got, cancelled) = tokio::join!(ctx.tasks.get(&submitted.task_id), ctx.tasks.cancel(&submitted.task_id));
                    assert_eq!(got.unwrap(), snapshot());
                    assert_eq!(cancelled.unwrap_err().code, TaskErrorCode::FailedPrecondition);
                }
                Ok(Object::new())
            },
            Hooks::default(),
        ));
        host.send(Ok(HostFrame::Hello { ipc_major: IPC_MAJOR, task_protocol: TASK_PROTOCOL, stream_protocol: STREAM_PROTOCOL + 1, reload_protocol: 0, bridge_protocol: 0, task_progress_protocol: 0, task_cancel_protocol: 0 })).await?;
        assert!(matches!(read_frame(&mut replies).await?, Some(WorkerFrame::Ready { async_actions, .. }) if async_actions == ["work"]));
        let call = |sequence, action: &str, task_id: Option<String>| HostFrame::Call {
            sequence, request_id: "outer".into(), action: action.into(), input: Object::new(), task_id, task_generation: None,
        };
        host.send(Ok(call(7, "manage", None))).await?;
        assert!(matches!(read_frame(&mut replies).await?, Some(WorkerFrame::TaskRequest { sequence: 1, request: TaskRequest::Submit { action, request_id, .. } }) if action == "work" && request_id == "r-1"));
        host.send(Ok(HostFrame::TaskReply { sequence: 1, result: Ok(snapshot()) })).await?;
        let mut by_request = Vec::new();
        for expected_sequence in [2, 3] {
            let Some(WorkerFrame::TaskRequest {sequence, request}) = read_frame(&mut replies).await? else { panic!("expected task request") };
            assert_eq!(sequence, expected_sequence);
            by_request.push((sequence, request));
        }
        // 先回送重复序号，再反序回送当前两个请求；错误不得完成 Get。
        let bad = TaskError { code: TaskErrorCode::FailedPrecondition, message: "fixture".into() };
        host.send(Ok(HostFrame::TaskReply { sequence: 1, result: Err(bad.clone()) })).await?;
        for (sequence, request) in by_request.into_iter().rev() {
            let result = match request {
                TaskRequest::Get { task_id } => { assert_eq!(task_id, "t-1"); Ok(snapshot()) }
                TaskRequest::Cancel { task_id } => { assert_eq!(task_id, "t-1"); Err(bad.clone()) }
                _ => panic!("unexpected task request"),
            };
            host.send(Ok(HostFrame::TaskReply { sequence, result })).await?;
        }
        assert!(matches!(read_frame(&mut replies).await?, Some(WorkerFrame::Result { sequence: 7, .. })));
        host.send(Ok(call(8, "work", None))).await?;
        assert!(matches!(read_frame(&mut replies).await?, Some(WorkerFrame::Error { sequence: 8, code: CallCode::InvalidArgument, .. })));
        host.send(Ok(call(9, "work", Some("t-1".into())))).await?;
        assert!(matches!(read_frame(&mut replies).await?, Some(WorkerFrame::Result { sequence: 9, .. })));
        host.send(Ok(HostFrame::Shutdown)).await?;
        serving.await??;
        Ok::<(), anyhow::Error>(())
    }).await??;
    Ok(())
}

#[tokio::test]
async fn cooperative_cancel_requires_matching_task_generation_and_sequence() -> Result<()> {
    let (host, reader) = tokio::sync::mpsc::channel(8);
    let (writer, mut replies) = tokio::io::duplex(4096);
    let serving = tokio::spawn(serve_frames(
        reader,
        writer,
        "demo",
        "1.0.0",
        vec![action("work"), action("probe")],
        Some(vec!["work".into()]),
        None,
        |call, ctx| async move {
            if call.action == "work" {
                ctx.cancelled().await;
                assert!(ctx.is_cancellation_requested());
                Err(ctx.complete_cancelled())
            } else {
                assert!(!ctx.is_cancellation_requested());
                assert!(matches!(
                    ctx.complete_cancelled().code,
                    CallCode::OutcomeUnknown
                ));
                Ok(Object::new())
            }
        },
        Hooks::default().with_cooperative_task_cancellation(["work"]),
    ));
    timeout(Duration::from_secs(5), async {
        host.send(Ok(HostFrame::Hello {
            ipc_major: IPC_MAJOR, task_protocol: TASK_PROTOCOL, stream_protocol: 0,
            reload_protocol: 0, bridge_protocol: 0, task_progress_protocol: 0, task_cancel_protocol: TASK_CANCEL_PROTOCOL,
        })).await?;
        assert!(matches!(read_frame(&mut replies).await?, Some(WorkerFrame::Ready { cooperative_actions, .. }) if cooperative_actions == ["work"]));
        let call = |sequence, action: &str, task: Option<(&str, u64)>| HostFrame::Call {
            sequence, request_id: format!("req-{sequence}"), action: action.into(), input: Object::new(),
            task_id: task.map(|(id, _)| id.into()), task_generation: task.map(|(_, generation)| generation),
        };
        let cancel = |sequence, id: &str, generation| HostFrame::TaskCancel { sequence, task_id: id.into(), generation };
        host.send(Ok(call(1, "work", Some(("task", 31))))).await?;
        host.send(Ok(cancel(1, "task", 30))).await?;
        host.send(Ok(cancel(1, "other", 31))).await?;
        host.send(Ok(cancel(2, "task", 31))).await?;
        host.send(Ok(call(2, "probe", None))).await?;
        assert!(matches!(read_frame(&mut replies).await?, Some(WorkerFrame::Result { sequence: 2, .. })));
        assert!(timeout(Duration::from_millis(30), read_frame::<_, WorkerFrame>(&mut replies)).await.is_err());
        host.send(Ok(cancel(1, "task", 31))).await?;
        host.send(Ok(cancel(1, "task", 31))).await?;
        assert!(matches!(read_frame(&mut replies).await?, Some(WorkerFrame::Error { sequence: 1, code: CallCode::Cancelled, .. })));
        host.send(Ok(HostFrame::Shutdown)).await?;
        serving.await??;
        Ok::<(), anyhow::Error>(())
    }).await??;
    Ok(())
}
