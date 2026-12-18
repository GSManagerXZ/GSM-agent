#![cfg(windows)]

use gsm_plugin_sdk::{
    BRIDGE_PROTOCOL, BridgePacket, BridgeSide, CallCode, HostFrame, IPC_MAJOR, RELOAD_PROTOCOL,
    TASK_CANCEL_PROTOCOL, TASK_PROGRESS_PROTOCOL, TASK_PROTOCOL, WorkerFrame, read_frame,
    write_frame,
};
use serde_json::{Value, json};
use std::{fs, process::Stdio};
use tokio::{
    process::{ChildStdout, Command},
    time::{Duration, timeout},
};
use uuid::Uuid;

async fn next(reader: &mut ChildStdout) -> WorkerFrame {
    loop {
        match timeout(Duration::from_secs(5), read_frame(reader))
            .await
            .unwrap()
            .unwrap()
            .unwrap()
        {
            WorkerFrame::TaskProgress { .. } | WorkerFrame::BridgePacket { .. } => (),
            other => return other,
        }
    }
}

fn call(sequence: u64, action: &str, input: Value, task: Option<Uuid>) -> HostFrame {
    HostFrame::Call {
        sequence,
        request_id: format!("fixture-{sequence}"),
        action: action.into(),
        input: input.as_object().unwrap().clone(),
        task_id: task.map(|id| id.to_string()),
        task_generation: task.map(|_| 1),
    }
}

#[tokio::test]
async fn reload_while_waiting_for_provider_does_not_start_stale_install() {
    let state = tempfile::tempdir().unwrap();
    let game = tempfile::tempdir().unwrap();
    let source = tempfile::tempdir().unwrap();
    fs::write(source.path().join("steamcmd.exe"), b"MZfixture").unwrap();
    let config = state.path().join("config.json");
    let mut child = Command::new(env!("CARGO_BIN_EXE_gsm-plugin-steam-deployment"))
        .env("GSM_NODE_STATE_DIRECTORY", state.path())
        .env("GSM_PLUGIN_CONFIG_PATH", &config)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let writer = child.stdin.as_mut().unwrap();
    let reader = child.stdout.as_mut().unwrap();
    write_frame(
        writer,
        &HostFrame::Hello {
            ipc_major: IPC_MAJOR,
            task_protocol: TASK_PROTOCOL,
            stream_protocol: 0,
            reload_protocol: RELOAD_PROTOCOL,
            bridge_protocol: BRIDGE_PROTOCOL,
            task_progress_protocol: TASK_PROGRESS_PROTOCOL,
            task_cancel_protocol: TASK_CANCEL_PROTOCOL,
        },
    )
    .await
    .unwrap();
    assert!(matches!(
        next(reader).await,
        WorkerFrame::Ready {
            has_config: true,
            reload_protocol: RELOAD_PROTOCOL,
            ..
        }
    ));
    let legacy = json!({"steamcmdDirectory":source.path()});
    write_frame(writer, &call(1, "environment.get", legacy.clone(), None))
        .await
        .unwrap();
    assert!(
        matches!(next(reader).await, WorkerFrame::Result {output,..} if output["steamcmdProblem"] == "notInitialized" && output["disableSteamcmdSelfUpdate"] == true && output["probeRequired"] == false)
    );
    fs::write(source.path().join("steam.dll"), b"MZfixture").unwrap();
    write_frame(writer, &call(2, "environment.get", legacy.clone(), None))
        .await
        .unwrap();
    let WorkerFrame::Result { output, .. } = next(reader).await else {
        panic!("未收到预检回执")
    };
    assert_eq!(output["probeRequired"], true);
    let mut bound = legacy.clone();
    bound["expectedSteamcmdConfigToken"] = output["steamcmdConfigToken"].clone();
    let task = Uuid::new_v4();
    write_frame(writer,&call(3,"deployment.run",json!({"game":{"directory":game.path(),"action":"install","appId":"896660"},"login":{"mode":"anonymous"},"environment":bound}),Some(task))).await.unwrap();
    let WorkerFrame::BridgeOpen {
        stream_id, params, ..
    } = next(reader).await
    else {
        panic!("未进入实例检查")
    };
    assert_eq!(params["taskId"], json!(task));
    fs::write(
        &config,
        br#"{"steamcmdDirectory":"","disableSteamcmdSelfUpdate":false}"#,
    )
    .unwrap();
    write_frame(writer, &HostFrame::Reload { sequence: 4 })
        .await
        .unwrap();
    assert!(matches!(
        next(reader).await,
        WorkerFrame::Reloaded {
            sequence: 4,
            error: None
        }
    ));
    write_frame(
        writer,
        &HostFrame::BridgePacket {
            stream_id,
            side: BridgeSide::Consumer,
            packet: BridgePacket::Event {
                value: json!({"safe":true}).as_object().unwrap().clone(),
            },
        },
    )
    .await
    .unwrap();
    assert!(
        matches!(next(reader).await,WorkerFrame::Error {sequence:3,code:CallCode::Unavailable,message,..} if message.starts_with("[STEAM_CONFIG_CHANGED]"))
    );
    assert!(fs::read_dir(game.path()).unwrap().next().is_none());
    assert!(
        gsm_steam_maintenance::Store::new(state.path())
            .lock()
            .unwrap()
            .is_empty()
    );
    write_frame(writer, &call(5, "environment.get", legacy, None))
        .await
        .unwrap();
    assert!(
        matches!(next(reader).await,WorkerFrame::Result {output,..} if output["steamcmdDirectory"] == "" && output["disableSteamcmdSelfUpdate"] == false && output["probeRequired"] == false)
    );
    write_frame(
        writer,
        &call(6, "environment.probe", bound, Some(Uuid::new_v4())),
    )
    .await
    .unwrap();
    assert!(
        matches!(next(reader).await,WorkerFrame::Error {sequence:6,code:CallCode::Unavailable,message,..} if message.starts_with("[STEAM_CONFIG_CHANGED]"))
    );
    write_frame(writer, &HostFrame::Shutdown).await.unwrap();
    assert!(
        timeout(Duration::from_secs(5), child.wait())
            .await
            .unwrap()
            .unwrap()
            .success()
    );
}
