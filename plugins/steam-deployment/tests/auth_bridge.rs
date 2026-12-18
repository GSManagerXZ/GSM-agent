#![cfg(target_os = "linux")]

use gsm_plugin_sdk::{
    BRIDGE_PROTOCOL, BridgePacket, BridgeSide, HostFrame, IPC_MAJOR, Object, TASK_CANCEL_PROTOCOL,
    TASK_PROGRESS_PROTOCOL, TASK_PROTOCOL, TaskRequest, TaskSnapshot, TaskState, WorkerFrame,
    read_frame, write_frame,
};
use serde_json::json;
use std::process::Stdio;
use tokio::{
    io::{AsyncRead, AsyncWrite},
    process::Command,
    time::{Duration, timeout},
};
use uuid::Uuid;

fn object(value: serde_json::Value) -> Object {
    value.as_object().unwrap().clone()
}

async fn send(writer: &mut (impl AsyncWrite + Unpin), frame: HostFrame) {
    write_frame(writer, &frame).await.unwrap();
}

async fn next(reader: &mut (impl AsyncRead + Unpin)) -> WorkerFrame {
    timeout(Duration::from_secs(5), read_frame(reader))
        .await
        .unwrap()
        .unwrap()
        .unwrap()
}

async fn event(writer: &mut (impl AsyncWrite + Unpin), id: u64, value: serde_json::Value) {
    send(
        writer,
        HostFrame::BridgePacket {
            stream_id: id,
            side: BridgeSide::Consumer,
            packet: BridgePacket::Event {
                value: object(value),
            },
        },
    )
    .await;
}

async fn data(writer: &mut (impl AsyncWrite + Unpin), id: u64, bytes: &[u8]) {
    send(
        writer,
        HostFrame::BridgePacket {
            stream_id: id,
            side: BridgeSide::Consumer,
            packet: BridgePacket::data(bytes.to_vec()).unwrap(),
        },
    )
    .await;
}

async fn call(
    writer: &mut (impl AsyncWrite + Unpin),
    sequence: u64,
    action: &str,
    input: Object,
    task: Option<Uuid>,
) {
    send(
        writer,
        HostFrame::Call {
            sequence,
            request_id: format!("fixture-{sequence}"),
            action: action.into(),
            input,
            task_id: task.map(|id| id.to_string()),
            task_generation: task.map(|_| 1),
        },
    )
    .await;
}

async fn status(
    writer: &mut (impl AsyncWrite + Unpin),
    reader: &mut (impl AsyncRead + Unpin),
    task: Uuid,
    sequence: u64,
) -> serde_json::Value {
    call(
        writer,
        sequence,
        "auth.status",
        object(json!({"taskId":task})),
        None,
    )
    .await;
    loop {
        match next(reader).await {
            WorkerFrame::TaskRequest {
                sequence,
                request: TaskRequest::Get { .. },
            } => {
                let snapshot = TaskSnapshot {
                    task_id: task.to_string(),
                    plugin_id: "steam.deployment".into(),
                    action: "auth.run".into(),
                    request_id: "fixture".into(),
                    state: TaskState::Running,
                    created_at_ms: 0,
                    updated_at_ms: 0,
                    plugin_version: "fixture".into(),
                    generation: Some(1),
                    output: None,
                    error: None,
                    cancellation_requested: None,
                };
                send(
                    writer,
                    HostFrame::TaskReply {
                        sequence,
                        result: Ok(snapshot),
                    },
                )
                .await;
            }
            WorkerFrame::Result {
                sequence: got,
                output,
                ..
            } if got == sequence => return json!(output),
            _ => (),
        }
    }
}

async fn wait_phase(reader: &mut (impl AsyncRead + Unpin), phase: &str) {
    loop {
        if let WorkerFrame::TaskProgress { progress, .. } = next(reader).await {
            if progress.phase == phase {
                return;
            }
        }
    }
}

#[tokio::test]
async fn password_then_guard_cross_the_original_worker_bridge_once() {
    let state = tempfile::tempdir().unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(state.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_gsm-plugin-steam-deployment"))
        .env("GSM_NODE_STATE_DIRECTORY", state.path())
        .env("GSM_PLUGIN_CONFIG_PATH", state.path().join("steam.json"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut writer = child.stdin.take().unwrap();
    let mut reader = child.stdout.take().unwrap();
    send(
        &mut writer,
        HostFrame::Hello {
            ipc_major: IPC_MAJOR,
            task_protocol: TASK_PROTOCOL,
            stream_protocol: 0,
            reload_protocol: 0,
            bridge_protocol: BRIDGE_PROTOCOL,
            task_progress_protocol: TASK_PROGRESS_PROTOCOL,
            task_cancel_protocol: TASK_CANCEL_PROTOCOL,
        },
    )
    .await;
    assert!(matches!(next(&mut reader).await, WorkerFrame::Ready { .. }));
    let task = Uuid::new_v4();
    call(
        &mut writer,
        1,
        "auth.run",
        object(json!({"environment":{},"loginName":"fixture"})),
        Some(task),
    )
    .await;
    let account = loop {
        if let WorkerFrame::BridgeOpen {
            stream_id,
            operation,
            params,
            ..
        } = next(&mut reader).await
        {
            assert_eq!(operation, "accountIdle");
            event(
                &mut writer,
                stream_id,
                json!({"safe":true,"disableSteamcmdSelfUpdate":true}),
            )
            .await;
            break params["accountId"].as_str().unwrap().to_owned();
        }
    };
    let run = loop {
        if let WorkerFrame::BridgeOpen {
            stream_id,
            operation,
            params,
            ..
        } = next(&mut reader).await
        {
            assert_eq!(operation, "run");
            assert_eq!(params["stage"]["stage"], "login");
            assert_eq!(params["disableSteamcmdSelfUpdate"], true);
            break stream_id;
        }
    };
    event(&mut writer, run, json!({"type":"started"})).await;
    data(&mut writer, run, b"Pass").await;
    data(&mut writer, run, b"word:").await;
    wait_phase(&mut reader, "waitingForInput").await;
    let challenge = status(&mut writer, &mut reader, task, 2).await;
    assert_eq!(challenge["interaction"]["challenge"]["kind"], "password");
    let id = challenge["interaction"]["challenge"]["id"]
        .as_str()
        .unwrap();
    let response = object(
        json!({"taskId":task,"accountId":account,"challengeId":id,"value":"fixture-password"}),
    );
    call(&mut writer, 3, "auth.respond", response.clone(), None).await;
    let mut accepted = false;
    let mut wrote = false;
    while !accepted || !wrote {
        match next(&mut reader).await {
            WorkerFrame::Result { sequence: 3, .. } => accepted = true,
            WorkerFrame::BridgePacket {
                stream_id,
                packet: BridgePacket::Data { data },
                ..
            } if stream_id == run => {
                assert_eq!(data, "Zml4dHVyZS1wYXNzd29yZAo=");
                wrote = true;
                send(
                    &mut writer,
                    HostFrame::BridgePacket {
                        stream_id: run,
                        side: BridgeSide::Consumer,
                        packet: BridgePacket::Credit,
                    },
                )
                .await;
            }
            _ => (),
        }
    }
    call(&mut writer, 4, "auth.respond", response, None).await;
    loop {
        if let WorkerFrame::Error { sequence: 4, .. } = next(&mut reader).await {
            break;
        }
    }
    data(
        &mut writer,
        run,
        b"\r\nEnter the current code from your Steam Guard Mobile Authenticator app\r\nTwo-",
    )
    .await;
    data(&mut writer, run, b"factor code:").await;
    wait_phase(&mut reader, "waitingForInput").await;
    let challenge = status(&mut writer, &mut reader, task, 5).await;
    assert_eq!(challenge["interaction"]["challenge"]["kind"], "guardCode");
    assert_ne!(challenge["interaction"]["challenge"]["id"], id);
    let guard = object(
        json!({"taskId":task,"accountId":account,"challengeId":challenge["interaction"]["challenge"]["id"],"value":"fixture-code"}),
    );
    call(&mut writer, 6, "auth.respond", guard, None).await;
    let mut accepted = false;
    let mut wrote = false;
    while !accepted || !wrote {
        match next(&mut reader).await {
            WorkerFrame::Result { sequence: 6, .. } => accepted = true,
            WorkerFrame::BridgePacket {
                stream_id,
                packet: BridgePacket::Data { data },
                ..
            } if stream_id == run => {
                assert_eq!(data, "Zml4dHVyZS1jb2RlCg==");
                wrote = true;
            }
            _ => (),
        }
    }
    data(&mut writer, run, b"\r\nWaiting for user info...OK\r\n").await;
    event(&mut writer, run, json!({"type":"exited","code":0})).await;
    event(&mut writer, run, json!({"type":"cleaned"})).await;
    let verify = loop {
        if let WorkerFrame::BridgeOpen {
            stream_id,
            operation,
            params,
            ..
        } = next(&mut reader).await
        {
            assert_eq!(operation, "run");
            assert_eq!(params["stage"]["stage"], "verifyLogin");
            break stream_id;
        }
    };
    event(&mut writer, verify, json!({"type":"started"})).await;
    data(&mut writer, verify, b"Waiting for user info...OK\r\n").await;
    event(&mut writer, verify, json!({"type":"exited","code":0})).await;
    event(&mut writer, verify, json!({"type":"cleaned"})).await;
    loop {
        if let WorkerFrame::Result {
            sequence: 1,
            output,
            ..
        } = next(&mut reader).await
        {
            assert_eq!(output["cacheVerified"], true);
            break;
        }
    }
    send(&mut writer, HostFrame::Shutdown).await;
    timeout(Duration::from_secs(5), child.wait())
        .await
        .unwrap()
        .unwrap();
}
