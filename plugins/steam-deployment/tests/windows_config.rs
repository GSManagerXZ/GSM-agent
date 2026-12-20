#![cfg(windows)]

use gsm_plugin_sdk::{
    BRIDGE_PROTOCOL, BridgePacket, BridgeSide, CallCode, HostFrame, IPC_MAJOR, RELOAD_PROTOCOL,
    TASK_CANCEL_PROTOCOL, TASK_PROGRESS_PROTOCOL, TASK_PROTOCOL, WorkerFrame, read_frame,
    write_frame,
};
use serde_json::{Value, json};
use std::{fs, path::Path, process::Stdio};
use tokio::{
    process::{Child, ChildStdout, Command},
    time::{Duration, timeout},
};
use uuid::Uuid;

async fn frame(reader: &mut ChildStdout) -> WorkerFrame {
    timeout(Duration::from_secs(5), read_frame(reader))
        .await
        .unwrap()
        .unwrap()
        .unwrap()
}

async fn next(reader: &mut ChildStdout) -> WorkerFrame {
    loop {
        match frame(reader).await {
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

async fn start(state: &Path) -> Child {
    let executable = std::env::var_os("GSM_STEAM_QA_PLUGIN")
        .unwrap_or_else(|| env!("CARGO_BIN_EXE_gsm-plugin-steam-deployment").into());
    let mut child = Command::new(executable)
        .env("GSM_NODE_STATE_DIRECTORY", state)
        .env("GSM_PLUGIN_CONFIG_PATH", state.join("config.json"))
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
    child
}

#[tokio::test]
async fn reload_while_waiting_for_provider_does_not_start_stale_install() {
    let state = tempfile::tempdir().unwrap();
    let game = tempfile::tempdir().unwrap();
    let source = tempfile::tempdir().unwrap();
    fs::write(source.path().join("steamcmd.exe"), b"MZfixture").unwrap();
    let config = state.path().join("config.json");
    let mut child = start(state.path()).await;
    let writer = child.stdin.as_mut().unwrap();
    let reader = child.stdout.as_mut().unwrap();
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

#[tokio::test]
async fn mobile_approval_requires_independent_private_conpty_proof() {
    let source = tempfile::tempdir().unwrap();
    assert!(
        Command::new("rustc")
            .args(["--edition=2024", "tests/fixtures/mobile.rs", "-o"])
            .arg(source.path().join("steamcmd.exe"))
            .status()
            .await
            .unwrap()
            .success()
    );
    fs::write(source.path().join("steam.dll"), b"MZfixture").unwrap();
    for (case, verify, reason) in [
        ("complete", true, ""),
        ("challenge", true, "STEAM_AUTH_REQUIRED"),
        ("partial", true, "STEAM_AUTH_RECEIPT_UNRECOGNIZED"),
        ("empty", true, "STEAM_AUTH_RECEIPT_UNRECOGNIZED"),
        ("mixed", true, "STEAM_AUTH_RECEIPT_UNRECOGNIZED"),
        ("nonzero", true, "STEAM_AUTH_PROCESS_FAILED"),
        ("timeout", true, "STEAM_CONNECTION_FAILED"),
        ("cancel", true, "cancelled"),
        ("failed", false, "STEAM_AUTH_PROCESS_FAILED"),
        ("expired", false, "STEAM_CONNECTION_FAILED"),
        ("existing", false, "STEAM_AUTH_RECEIPT_UNRECOGNIZED"),
    ] {
        let state = tempfile::tempdir().unwrap();
        let config = json!({"steamcmdDirectory":source.path()});
        fs::write(state.path().join("config.json"), config.to_string()).unwrap();
        let mut child = start(state.path()).await;
        let writer = child.stdin.as_mut().unwrap();
        let reader = child.stdout.as_mut().unwrap();
        let root = state.path().join("steam-deployment-data");
        let accounts = root.join("accounts.json");
        let mut input = json!({"environment":{},"loginName":case});
        let existing = if case == "existing" {
            let id = Uuid::new_v4().to_string();
            input["accountId"] = json!(id);
            let profile = root.join("accounts").join(&id);
            fs::create_dir(&profile).unwrap();
            fs::write(profile.join("old.cache"), b"old").unwrap();
            let old = json!({"activeAccountId":id,"accounts":{(id.clone()):{
                "accountId":id,"loginName":case,"authenticatedAtMs":1
            }}})
            .to_string();
            fs::write(&accounts, &old).unwrap();
            Some((profile, old))
        } else {
            None
        };
        let task = Uuid::new_v4();
        write_frame(writer, &call(1, "auth.run", input, Some(task)))
            .await
            .unwrap();
        let mut prompted = false;
        let mut verifying = false;
        loop {
            match frame(reader).await {
                WorkerFrame::TaskProgress { progress, .. } => match progress.phase.as_str() {
                    "waitingForApproval" => prompted = true,
                    "verifyingCache" => {
                        assert!(prompted && verify, "{case}");
                        verifying = true;
                    }
                    "loadingSteamAPI" if case == "cancel" => {
                        assert!(verifying && !accounts.exists());
                        write_frame(
                            writer,
                            &HostFrame::TaskCancel {
                                sequence: 1,
                                task_id: task.to_string(),
                                generation: 1,
                            },
                        )
                        .await
                        .unwrap();
                    }
                    _ => (),
                },
                WorkerFrame::Result {
                    sequence: 1,
                    output,
                    ..
                } => {
                    assert_eq!(case, "complete");
                    assert_eq!(output["cacheVerified"], true);
                    let saved: Value =
                        serde_json::from_slice(&fs::read(&accounts).unwrap()).unwrap();
                    assert_eq!(saved["activeAccountId"], output["account"]["accountId"]);
                    assert_eq!(
                        saved["accounts"][saved["activeAccountId"].as_str().unwrap()],
                        output["account"]
                    );
                    break;
                }
                WorkerFrame::Error {
                    sequence: 1,
                    code,
                    message,
                    ..
                } => {
                    assert!(
                        case != "complete" && !message.contains("fixture-unknown"),
                        "{case}: {message}"
                    );
                    match reason {
                        "cancelled" => assert!(matches!(code, CallCode::Cancelled)),
                        "STEAM_AUTH_RECEIPT_UNRECOGNIZED" => {
                            let mode = if verify { "cache" } else { "interactive" };
                            assert!(matches!(code, CallCode::OutcomeUnknown));
                            assert!(message.contains(&format!("[{reason}] mode={mode}")));
                        }
                        _ => assert!(
                            matches!(code, CallCode::Unavailable)
                                && message.starts_with(&format!("[{reason}]")),
                            "{case}: {message}"
                        ),
                    }
                    if let Some((profile, old)) = existing {
                        assert_eq!(fs::read_to_string(&accounts).unwrap(), old);
                        assert_eq!(fs::read(profile.join("old.cache")).unwrap(), b"old");
                    } else {
                        assert!(!accounts.try_exists().unwrap());
                    }
                    break;
                }
                other => panic!("{case}: 非预期回执 {other:?}"),
            }
        }
        assert!(prompted && verifying == verify, "{case}");
        write_frame(writer, &HostFrame::Shutdown).await.unwrap();
        assert!(
            timeout(Duration::from_secs(5), child.wait())
                .await
                .unwrap()
                .unwrap()
                .success()
        );
        state.close().unwrap();
    }
    source.close().unwrap();
}
