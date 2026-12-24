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

fn archive(name: &str, bytes: &[u8]) -> Vec<u8> {
    use std::io::{Cursor, Write};
    let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
    zip.start_file(name, zip::write::SimpleFileOptions::default())
        .unwrap();
    zip.write_all(bytes).unwrap();
    zip.finish().unwrap().into_inner()
}

async fn bootstrap(broken: bool) -> Vec<u8> {
    let source = tempfile::tempdir().unwrap();
    let exe = source.path().join("steamcmd.exe");
    let mut cmd = Command::new("rustc");
    if broken {
        cmd.args(["--cfg", "broken"]);
    }
    assert!(
        cmd.args(["--edition=2024", "tests/fixtures/bootstrap.rs", "-o"])
            .arg(&exe)
            .status()
            .await
            .unwrap()
            .success()
    );
    archive("steamcmd.exe", &fs::read(exe).unwrap())
}

async fn network(reader: &mut ChildStdout) -> u64 {
    let packet = next(reader).await;
    let WorkerFrame::BridgeOpen {
        stream_id,
        provider_id,
        operation,
        params,
        ..
    } = packet
    else {
        panic!("没有收到下载请求：{packet:?}")
    };
    assert_eq!(provider_id, "network.egress");
    assert_eq!(operation, "request");
    assert_eq!(params["method"], "GET");
    assert_eq!(
        params["url"],
        "https://steamcdn-a.akamaihd.net/client/installer/steamcmd.zip"
    );
    stream_id
}

async fn respond(
    writer: &mut tokio::process::ChildStdin,
    reader: &mut ChildStdout,
    stream_id: u64,
    data: Vec<u8>,
) {
    let head = json!({"type":"headers", "protocol":"http1", "headers":[], "status":200, "contentLength":data.len()});
    let event = BridgePacket::Event {
        value: head.as_object().unwrap().clone(),
    };
    let packet = |packet| HostFrame::BridgePacket {
        stream_id,
        side: BridgeSide::Consumer,
        packet,
    };
    for value in std::iter::once(event).chain(
        data.chunks(32 * 1024)
            .map(|chunk| BridgePacket::data(chunk.to_vec()).unwrap()),
    ) {
        write_frame(writer, &packet(value)).await.unwrap();
        loop {
            match frame(reader).await {
                WorkerFrame::BridgePacket {
                    packet: BridgePacket::Credit,
                    ..
                } => break,
                WorkerFrame::BridgePacket {
                    packet: BridgePacket::Eof,
                    ..
                } => (),
                other => panic!("下载意外结束：{other:?}"),
            }
        }
    }
    for value in [BridgePacket::Eof, BridgePacket::Close { error: None }] {
        write_frame(writer, &packet(value)).await.unwrap();
    }
}

#[tokio::test]
async fn install_is_persistent_and_does_not_accept_a_destination_or_url() {
    use gsm_plugin_sdk::TaskRequest;
    let state = tempfile::tempdir().unwrap();
    let mut child = start(state.path()).await;
    let writer = child.stdin.as_mut().unwrap();
    let reader = child.stdout.as_mut().unwrap();
    for (seq, bad) in [
        (1, json!({"url":"https://example.invalid"})),
        (2, json!({"destination":"any"})),
    ] {
        write_frame(writer, &call(seq, "environment.install.submit", bad, None))
            .await
            .unwrap();
        assert!(matches!(
            next(reader).await,
            WorkerFrame::Error {
                code: CallCode::InvalidArgument,
                ..
            }
        ));
    }
    write_frame(
        writer,
        &call(3, "environment.install.submit", json!({}), None),
    )
    .await
    .unwrap();
    let WorkerFrame::TaskRequest {
        sequence,
        request:
            TaskRequest::Submit {
                request_id,
                action,
                input,
            },
    } = next(reader).await
    else {
        panic!("没有登记持久任务")
    };
    assert_eq!(request_id, "fixture-3");
    assert_eq!(action, "environment.install");
    assert!(input.is_empty());
    let task = Uuid::new_v4();
    let snapshot = json!({"taskId":task,"pluginId":"steam.deployment","requestId":request_id,"action":action,"state":"queued","createdAtMs":1,"updatedAtMs":1,"pluginVersion":env!("CARGO_PKG_VERSION")});
    write_frame(
        writer,
        &HostFrame::TaskReply {
            sequence,
            result: Ok(serde_json::from_value(snapshot).unwrap()),
        },
    )
    .await
    .unwrap();
    assert!(
        matches!(next(reader).await,WorkerFrame::Result{output,..} if output["task"]["taskId"] == json!(task) && output["task"]["requestId"] == "fixture-3")
    );
    write_frame(writer, &HostFrame::Shutdown).await.unwrap();
    assert!(child.wait().await.unwrap().success());
}

#[tokio::test]
async fn install_never_publishes_partial_work_and_recovers_across_workers() {
    let state = tempfile::tempdir().unwrap();
    let legacy = tempfile::tempdir().unwrap();
    let path = state.path().join("steam-deployment-data").join("steamcmd");
    let legacy_input = json!({"steamcmdDirectory":legacy.path()});
    let mut child = start(state.path()).await;
    let original = fs::read(state.path().join("config.json")).unwrap();
    let writer = child.stdin.as_mut().unwrap();
    let reader = child.stdout.as_mut().unwrap();
    write_frame(
        writer,
        &call(1, "environment.get", legacy_input.clone(), None),
    )
    .await
    .unwrap();
    let WorkerFrame::Result { output, .. } = next(reader).await else {
        panic!("缺少预检回执")
    };
    assert_eq!(output["steamcmdProblem"], "directoryMissing");
    let mut bound = legacy_input.clone();
    bound["expectedSteamcmdConfigToken"] = output["steamcmdConfigToken"].clone();
    let install = |seq, task| call(seq, "environment.install", bound.clone(), Some(task));
    let first = Uuid::new_v4();
    write_frame(writer, &install(2, first)).await.unwrap();
    network(reader).await;
    // 首个任务阻塞在模拟下载，另一代 Worker 不能重复下载，也不应看见候选目录。
    let mut other = start(state.path()).await;
    let tx = other.stdin.as_mut().unwrap();
    let rx = other.stdout.as_mut().unwrap();
    write_frame(tx, &install(3, Uuid::new_v4())).await.unwrap();
    assert!(
        matches!(next(rx).await,WorkerFrame::Error{message,..} if message.starts_with("[STEAM_INSTALL_BUSY]"))
    );
    write_frame(tx, &call(4, "environment.get", json!({}), None))
        .await
        .unwrap();
    assert!(
        matches!(next(rx).await,WorkerFrame::Result{output,..} if output["steamcmdProblem"] == "directoryMissing" && output["ready"] == false)
    );
    write_frame(
        writer,
        &HostFrame::TaskCancel {
            sequence: 2,
            task_id: first.to_string(),
            generation: 1,
        },
    )
    .await
    .unwrap();
    assert!(matches!(
        next(reader).await,
        WorkerFrame::Error {
            code: CallCode::Cancelled,
            ..
        }
    ));
    assert!(!path.exists());
    for (seq, data, error) in [
        (
            5,
            archive("../steamcmd.exe", b"MZ"),
            "[STEAM_INSTALL_ARCHIVE]",
        ),
        (6, bootstrap(true).await, "[STEAM_INSTALL_VERIFY]"),
    ] {
        write_frame(writer, &install(seq, Uuid::new_v4()))
            .await
            .unwrap();
        let stream = network(reader).await;
        respond(writer, reader, stream, data).await;
        let result = next(reader).await;
        assert!(
            matches!(&result,WorkerFrame::Error{message,..} if message.starts_with(error)),
            "{result:?}"
        );
        assert!(!path.exists());
    }
    write_frame(writer, &install(7, Uuid::new_v4()))
        .await
        .unwrap();
    let stream = network(reader).await;
    respond(writer, reader, stream, bootstrap(false).await).await;
    let assert_directory = |directory: &Value| {
        let paths = format!("steamcmdDirectory={directory:?}, expected={path:?}");
        let actual = Path::new(directory.as_str().expect(&paths));
        assert!(actual.is_absolute(), "{paths}");
        assert_eq!(
            fs::canonicalize(actual).expect(&paths),
            fs::canonicalize(&path).expect(&paths),
            "{paths}"
        );
    };
    let result = next(reader).await;
    let WorkerFrame::Result { output, .. } = &result else {
        panic!("{result:?}");
    };
    assert_eq!(output["installed"], true, "{result:?}");
    assert_directory(&output["steamcmdDirectory"]);
    assert!(fs::read_dir(legacy.path()).unwrap().next().is_none());
    assert_eq!(
        fs::read(state.path().join("config.json")).unwrap(),
        original
    );
    write_frame(writer, &HostFrame::Shutdown).await.unwrap();
    assert!(child.wait().await.unwrap().success());
    write_frame(tx, &install(8, Uuid::new_v4())).await.unwrap();
    let again = next(rx).await;
    assert!(
        matches!(&again,WorkerFrame::Result{output,..} if output["installed"] == true),
        "{again:?}"
    );
    write_frame(tx, &call(9, "environment.get", legacy_input.clone(), None))
        .await
        .unwrap();
    let environment = next(rx).await;
    let WorkerFrame::Result { output, .. } = &environment else {
        panic!("{environment:?}");
    };
    assert_eq!(output["steamcmdManaged"], true, "{environment:?}");
    assert_eq!(output["ready"], true, "{environment:?}");
    assert_directory(&output["steamcmdDirectory"]);
    fs::write(legacy.path().join("steamcmd.exe"), b"broken").unwrap();
    write_frame(tx, &install(13, Uuid::new_v4())).await.unwrap();
    assert!(
        matches!(next(rx).await,WorkerFrame::Error{message,..} if message.starts_with("[STEAM_INSTALL_SOURCE]"))
    );
    write_frame(tx, &call(10, "environment.get", legacy_input.clone(), None))
        .await
        .unwrap();
    assert!(
        matches!(next(rx).await,WorkerFrame::Result{output,..} if output["steamcmdProblem"] == "directoryInvalid" && output["steamcmdManaged"] == false)
    );
    fs::write(
        state.path().join("config.json"),
        br#"{"steamcmdDirectory":""}"#,
    )
    .unwrap();
    write_frame(tx, &HostFrame::Reload { sequence: 11 })
        .await
        .unwrap();
    assert!(matches!(
        next(rx).await,
        WorkerFrame::Reloaded { error: None, .. }
    ));
    write_frame(tx, &call(12, "environment.get", legacy_input, None))
        .await
        .unwrap();
    assert!(
        matches!(next(rx).await,WorkerFrame::Result{output,..} if output["ready"] == true && output["steamcmdManaged"] == true)
    );
    write_frame(tx, &HostFrame::Shutdown).await.unwrap();
    assert!(other.wait().await.unwrap().success());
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
