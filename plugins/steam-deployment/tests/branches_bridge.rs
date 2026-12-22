#![cfg(target_os = "linux")]

use gsm_plugin_sdk::{
    BRIDGE_PROTOCOL, BridgePacket, BridgeSide, CallCode, HostFrame, IPC_MAJOR, MAX_BRIDGE_DATA,
    Object, TASK_CANCEL_PROTOCOL, TASK_PROGRESS_PROTOCOL, TASK_PROTOCOL, TaskRequest, TaskSnapshot,
    TaskState, WorkerFrame, read_frame, write_frame,
};
use serde_json::{Value, json};
use std::{collections::VecDeque, process::Stdio};
use tokio::{
    process::Command,
    time::{Duration, timeout},
};
use uuid::Uuid;

const LIMIT: Duration = Duration::from_secs(5);
const IMAGE: &str = "docker.io/xiaozhu674/game_container:steam-games-latest";

fn object(value: Value) -> Object {
    value.as_object().unwrap().clone()
}

fn image_id() -> Value {
    json!(format!("sha256:{}", "a".repeat(64)))
}

/// 形如 SteamCMD `app_info_print` 的输出：前缀日志、冷缓存首次空对象，第二次才是完整数据。
const PRINT: &str = "\x1b[32mLoading Steam API...OK\x1b[0m\r\nConnecting anonymously to Steam Public...OK\r\n\
     \"896660\"\r\n{}\r\n\
     \"896660\"\r\n{\r\n\
     \t\"depots\"\r\n\t{\r\n\
     \t\t\"beta\"\r\n\t\t{\r\n\t\t\t\"buildid\"\t\t\"15123456\"\r\n\t\t\t\"pwdrequired\"\t\t\"1\"\r\n\t\t}\r\n\
     \t\t\"branches\"\r\n\t\t{\r\n\
     \t\t\t\"experimental-1\"\r\n\t\t\t{\r\n\t\t\t\t\"buildid\"\t\t\"15200000\"\r\n\t\t\t\t\"lcsrequired\"\t\t\"1\"\r\n\t\t\t}\r\n\
     \t\t\t\"public\"\r\n\t\t\t{\r\n\t\t\t\t\"buildid\"\t\t\t\"15063060\"\r\n\t\t\t\t\"description\"\t\t\"\\\"Stable\\\" release\"\r\n\t\t\t\t\"timeupdated\"\t\t\"1725514950\"\r\n\t\t\t}\r\n\
     \t\t}\r\n\t}\r\n}\r\n";

struct Host {
    child: tokio::process::Child,
    writer: tokio::process::ChildStdin,
    reader: tokio::process::ChildStdout,
    state: tempfile::TempDir,
    // 等待信用时提前读到的帧，按原顺序留给后续断言。
    ahead: VecDeque<WorkerFrame>,
}

impl Host {
    async fn raw(&mut self) -> WorkerFrame {
        timeout(LIMIT, read_frame(&mut self.reader))
            .await
            .expect("worker 没有在期限内发出帧")
            .unwrap()
            .unwrap()
    }

    async fn next(&mut self) -> WorkerFrame {
        match self.ahead.pop_front() {
            Some(frame) => frame,
            None => self.raw().await,
        }
    }

    /// 等待插件打开指定的 helper 操作；任务进度不属于控制流。
    async fn open(&mut self, operation: &str) -> (u64, Object) {
        match self.significant().await {
            WorkerFrame::BridgeOpen {
                stream_id,
                operation: opened,
                params,
                provider_id,
                contract,
                version,
            } => {
                assert_eq!(opened, operation);
                assert_eq!(provider_id, "process.docker");
                assert_eq!(contract, "steam.deployment.helper");
                assert_eq!(version, 1);
                (stream_id, params)
            }
            other => panic!("unexpected frame {other:?}"),
        }
    }

    /// 任务进度和流关闭通知不属于控制流。
    async fn significant(&mut self) -> WorkerFrame {
        loop {
            match self.next().await {
                WorkerFrame::TaskProgress { .. } => (),
                WorkerFrame::BridgePacket {
                    packet: BridgePacket::Close { .. },
                    ..
                } => (),
                other => return other,
            }
        }
    }

    /// 等待指定调用的终态；返回输出或错误码与消息。
    async fn settled(&mut self, sequence: u64) -> Result<Value, (CallCode, String)> {
        match self.significant().await {
            WorkerFrame::Result {
                sequence: got,
                output,
                ..
            } if got == sequence => Ok(Value::Object(output)),
            WorkerFrame::Error {
                sequence: got,
                code,
                message,
                ..
            } if got == sequence => Err((code, message)),
            other => panic!("unexpected frame {other:?}"),
        }
    }

    async fn write(&mut self, frame: &HostFrame) {
        write_frame(&mut self.writer, frame).await.unwrap();
    }

    async fn packet(&mut self, stream: u64, packet: BridgePacket) {
        self.write(&HostFrame::BridgePacket {
            stream_id: stream,
            side: BridgeSide::Consumer,
            packet,
        })
        .await;
    }

    /// 发送一个数据或事件包，并等到插件归还信用后再继续；否则连续的包会超出桥接额度。
    async fn deliver(&mut self, stream: u64, packet: BridgePacket) {
        self.packet(stream, packet).await;
        loop {
            match self.raw().await {
                WorkerFrame::BridgePacket {
                    stream_id,
                    packet: BridgePacket::Credit,
                    ..
                } if stream_id == stream => return,
                other => self.ahead.push_back(other),
            }
        }
    }

    async fn event(&mut self, stream: u64, value: Value) {
        self.deliver(
            stream,
            BridgePacket::Event {
                value: object(value),
            },
        )
        .await;
    }

    async fn data(&mut self, stream: u64, bytes: &[u8]) {
        let chunk = MAX_BRIDGE_DATA / 2;
        for part in bytes.chunks(chunk) {
            self.deliver(stream, BridgePacket::data(part.to_vec()).unwrap())
                .await;
        }
    }

    /// 以宿主持久任务的方式提交 `branches.list`，并回答能力预检；返回 run 流及其参数。
    async fn inspect(
        &mut self,
        sequence: u64,
        task: Uuid,
        input: Value,
        preflight: Value,
    ) -> (u64, Value) {
        self.write(&HostFrame::Call {
            sequence,
            request_id: format!("fixture-{sequence}"),
            action: "branches.list".into(),
            input: object(input),
            task_id: Some(task.to_string()),
            task_generation: Some(1),
        })
        .await;
        let (stream, params) = self.open("preflight").await;
        assert!(params.is_empty());
        self.event(stream, preflight).await;
        let (stream, params) = self.open("run").await;
        (stream, Value::Object(params))
    }

    async fn call(&mut self, sequence: u64, action: &str, input: Value, task: Option<Uuid>) {
        self.write(&HostFrame::Call {
            sequence,
            request_id: format!("fixture-{sequence}"),
            action: action.into(),
            input: object(input),
            task_id: task.map(|task| task.to_string()),
            task_generation: task.map(|_| 1),
        })
        .await;
    }

    /// 插件自己发往提供方的桥接包。
    async fn outgoing(&mut self, stream: u64) -> BridgePacket {
        match self.significant().await {
            WorkerFrame::BridgePacket {
                stream_id,
                side: BridgeSide::Consumer,
                packet,
            } if stream_id == stream => packet,
            other => panic!("unexpected frame {other:?}"),
        }
    }

    /// 回答插件对原任务快照的查询。
    async fn reply_snapshot(
        &mut self,
        sequence: u64,
        task: &str,
        snapshot: TaskState,
        action: &str,
    ) {
        self.write(&HostFrame::TaskReply {
            sequence,
            result: Ok(TaskSnapshot {
                task_id: task.into(),
                plugin_id: "steam.deployment".into(),
                action: action.into(),
                request_id: "fixture".into(),
                state: snapshot,
                created_at_ms: 0,
                updated_at_ms: 0,
                plugin_version: env!("CARGO_PKG_VERSION").into(),
                generation: Some(1),
                output: None,
                error: None,
                cancellation_requested: None,
            }),
        })
        .await;
    }

    /// 等待插件核对原任务快照后打开 `taskReconcile`；返回流及其参数。
    async fn open_task_reconcile(
        &mut self,
        original: Uuid,
        snapshot: TaskState,
        action: &str,
    ) -> (u64, Object) {
        loop {
            match self.significant().await {
                WorkerFrame::TaskRequest {
                    sequence,
                    request: TaskRequest::Get { task_id },
                } => {
                    assert_eq!(task_id, original.to_string());
                    self.reply_snapshot(sequence, &task_id, snapshot, action)
                        .await;
                }
                WorkerFrame::BridgeOpen {
                    stream_id,
                    operation,
                    params,
                    ..
                } => {
                    assert_eq!(operation, "taskReconcile");
                    return (stream_id, params);
                }
                other => panic!("unexpected frame {other:?}"),
            }
        }
    }

    /// 等待并回答对原任务的快照查询；之后不应再有桥接流，调用以错误结束。
    async fn settled_after_snapshot(
        &mut self,
        sequence: u64,
        original: Uuid,
        snapshot: TaskState,
        action: &str,
    ) -> (CallCode, String) {
        loop {
            match self.significant().await {
                WorkerFrame::TaskRequest {
                    sequence: request,
                    request: TaskRequest::Get { task_id },
                } => {
                    assert_eq!(task_id, original.to_string());
                    self.reply_snapshot(request, &task_id, snapshot, action)
                        .await;
                }
                WorkerFrame::Error {
                    sequence: got,
                    code,
                    message,
                    ..
                } if got == sequence => return (code, message),
                other => panic!("unexpected frame {other:?}"),
            }
        }
    }

    /// 核对本身是宿主持久任务，但不参与协作取消：宿主不派发取消代次。
    async fn reconcile(&mut self, sequence: u64, original: Uuid) {
        self.write(&HostFrame::Call {
            sequence,
            request_id: format!("fixture-{sequence}"),
            action: "operation.reconcile".into(),
            input: object(json!({"taskId":original})),
            task_id: Some(Uuid::new_v4().to_string()),
            task_generation: None,
        })
        .await;
    }

    fn transient(&self, nonce: &str) -> std::path::PathBuf {
        self.state
            .path()
            .join("steam-deployment-data")
            .join("transient")
            .join(nonce)
    }

    fn transients(&self) -> Vec<std::ffi::OsString> {
        let mut left: Vec<_> = std::fs::read_dir(
            self.state
                .path()
                .join("steam-deployment-data")
                .join("transient"),
        )
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
        left.sort();
        left
    }

    /// 正常关停，并确认插件没有再打开任何桥接流。
    async fn finish(&mut self) {
        self.write(&HostFrame::Shutdown).await;
        let drained = async {
            while let Some(frame) = read_frame(&mut self.reader).await.unwrap() {
                assert!(
                    !matches!(frame, WorkerFrame::BridgeOpen { .. }),
                    "关停后不应再有桥接流：{frame:?}"
                );
            }
        };
        timeout(LIMIT, drained).await.unwrap();
        timeout(LIMIT, self.child.wait()).await.unwrap().unwrap();
    }
}

async fn start() -> Host {
    let state = tempfile::tempdir().unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(state.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    let executable = std::env::var_os("GSM_STEAM_QA_PLUGIN")
        .unwrap_or_else(|| env!("CARGO_BIN_EXE_gsm-plugin-steam-deployment").into());
    let mut child = Command::new(executable)
        .env("GSM_NODE_STATE_DIRECTORY", state.path())
        .env("GSM_PLUGIN_CONFIG_PATH", state.path().join("steam.json"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut host = Host {
        writer: child.stdin.take().unwrap(),
        reader: child.stdout.take().unwrap(),
        child,
        state,
        ahead: VecDeque::new(),
    };
    host.write(&HostFrame::Hello {
        ipc_major: IPC_MAJOR,
        task_protocol: TASK_PROTOCOL,
        stream_protocol: 0,
        reload_protocol: gsm_plugin_sdk::RELOAD_PROTOCOL,
        bridge_protocol: BRIDGE_PROTOCOL,
        task_progress_protocol: TASK_PROGRESS_PROTOCOL,
        task_cancel_protocol: TASK_CANCEL_PROTOCOL,
    })
    .await;
    let WorkerFrame::Ready {
        actions,
        async_actions,
        cooperative_actions,
        imports,
        ..
    } = host.next().await
    else {
        panic!("worker 没有就绪")
    };
    let names: Vec<_> = actions.iter().map(|action| action.name.as_str()).collect();
    for name in [
        "branches.list",
        "branches.submit",
        "environment.get",
        "deployment.submit",
    ] {
        assert!(names.contains(&name), "{name}");
    }
    assert!(async_actions.contains(&"branches.list".to_string()));
    assert!(cooperative_actions.contains(&"branches.list".to_string()));
    let submit = actions
        .iter()
        .find(|action| action.name == "branches.submit")
        .unwrap();
    assert_eq!(submit.input_schema["required"], json!(["appId"]));
    assert_eq!(submit.input_schema["additionalProperties"], json!(false));
    assert!(
        imports
            .iter()
            .any(|capability| capability.provider_id == "process.docker"
                && capability.contract == "steam.deployment.helper"
                && capability.operations.contains(&"run".to_string()))
    );
    host
}

fn ready() -> Value {
    json!({"imageId":image_id(),"image":IMAGE,"prefetchAppInfo":true,"betaBranch":true,"inspectAppInfo":true,"disableSteamcmdSelfUpdate":true})
}

#[tokio::test]
async fn native_steam_uses_private_pty_and_only_the_native_maintenance_bridge() {
    use std::{fs, os::unix::fs::PermissionsExt};
    let mut host = start().await;
    let native = json!({"runtime":"native"});
    host.call(1, "environment.get", native.clone(), None).await;
    let missing = host.settled(1).await.unwrap();
    assert_eq!(missing["steamcmdProblem"], "directoryMissing");
    assert_eq!(missing["ready"], false);
    assert_eq!(missing["steamcmdManaged"], false);
    assert!(missing.get("imageId").is_none());
    host.call(2, "environment.install.submit", json!({}), None)
        .await;
    assert!(matches!(
        host.settled(2).await.unwrap_err().0,
        CallCode::InvalidArgument
    ));

    let source = tempfile::tempdir().unwrap();
    let dir = source.path();
    fs::create_dir(dir.join("linux32")).unwrap();
    fs::write(dir.join("linux32/steamcmd"), b"\x7fELF").unwrap();
    fs::write(dir.join("linux32/steamclient.so"), b"\x7fELF").unwrap();
    fs::write(dir.join("loginusers.vdf"), "source").unwrap();
    // 夹具不联网：要求私有 HOME、无宿主配置环境变量，下载目标由独立参数给出。
    fs::write(
        dir.join("steamcmd.sh"),
        r#"#!/bin/sh
set -eu
test -t 0 && test "$HOME" = "$PWD" && test -z "${GSM_NODE_STATE_DIRECTORY:-}" || exit 90
test -f steam.cfg && test ! -e loginusers.vdf && test -x linux32/steamcmd || exit 91
echo 'Loading Steam API...OK'
while [ "$#" -gt 0 ]; do
  case "$1" in
    +force_install_dir) target=$2; shift ;;
    +login) echo 'Waiting for user info...OK'; shift ;;
    +app_update) mkdir -p "$target/steamapps"
      echo '"AppState" { "appid" "896660" }' > "$target/steamapps/appmanifest_896660.acf"
      echo "Success! App '896660' fully installed." ;;
  esac
  shift
done
echo 'Unloading Steam API...OK'
"#,
    )
    .unwrap();
    for file in ["steamcmd.sh", "linux32/steamcmd"] {
        fs::set_permissions(dir.join(file), fs::Permissions::from_mode(0o700)).unwrap();
    }
    fs::write(
        host.state.path().join("steam.json"),
        json!({"steamcmdDirectory":dir}).to_string(),
    )
    .unwrap();
    host.write(&HostFrame::Reload { sequence: 3 }).await;
    assert!(matches!(
        host.significant().await,
        WorkerFrame::Reloaded { error: None, .. }
    ));
    host.call(4, "environment.get", native.clone(), None).await;
    let report = host.settled(4).await.unwrap();
    assert_eq!(report["steamcmdDirectory"], json!(dir));
    assert_eq!(report["probeRequired"], true);
    let env =
        json!({"runtime":"native","expectedSteamcmdConfigToken":report["steamcmdConfigToken"]});
    host.call(5, "environment.probe", env.clone(), Some(Uuid::new_v4()))
        .await;
    assert_eq!(host.settled(5).await.unwrap()["ready"], true);
    host.call(6, "environment.get", native, None).await;
    assert_eq!(host.settled(6).await.unwrap()["ready"], true);
    host.call(
        7,
        "auth.run",
        json!({"environment":env,"loginName":"fixture"}),
        Some(Uuid::new_v4()),
    )
    .await;
    let account = host.settled(7).await.unwrap();
    assert_eq!(account["cacheVerified"], true);

    let game = tempfile::Builder::new()
        .prefix("game directory ")
        .tempdir()
        .unwrap();
    let id = Uuid::new_v4();
    for (seq, action, safe) in [
        (8, "install", true),
        (9, "update", false),
        (10, "update", true),
    ] {
        let task = Uuid::new_v4();
        let mut request = json!({"action":action,"appId":"896660","directory":game.path()});
        if action != "install" {
            request["instanceId"] = json!(id);
            request["revision"] = json!("2");
        }
        host.call(seq,"deployment.run",json!({"game":request,"environment":env,"login":{"mode":"account","accountId":account["account"]["accountId"]}}),Some(task)).await;
        let WorkerFrame::BridgeOpen {
            provider_id,
            stream_id,
            operation,
            params,
            ..
        } = host.significant().await
        else {
            panic!("未核验原生实例")
        };
        assert_eq!(provider_id, "process.native");
        assert_eq!(operation, "check");
        assert_eq!(params["taskId"], json!(task));
        assert!(!params.contains_key("directoryLayout"));
        if action != "install" {
            assert_eq!(params["instanceId"], json!(id));
            assert_eq!(params["revision"], "2");
        }
        host.event(stream_id, json!({"safe":safe})).await;
        let result = host.settled(seq).await;
        if safe {
            let reply = result.unwrap();
            assert_eq!(reply["completed"], true);
            assert!(reply.get("directoryLayout").is_none());
        } else {
            assert!(result.unwrap_err().1.contains("STEAM_NATIVE_CHECK_FAILED"));
        }
    }
    assert!(
        game.path()
            .join("steamapps/appmanifest_896660.acf")
            .is_file()
    );
    assert!(host.transients().is_empty());
    assert!(!dir.join("steam.cfg").exists());
    fs::write(dir.join("steamcmd.sh"), b"#!/bin/sh\nexit 127\n").unwrap();
    host.call(11, "environment.probe", env, Some(Uuid::new_v4()))
        .await;
    assert!(
        host.settled(11)
            .await
            .unwrap_err()
            .1
            .starts_with("[STEAM_LINUX_RUNTIME]")
    );
    host.finish().await;
}

#[tokio::test]
async fn docker_reconcile_cannot_release_unknown_native_task() {
    let mut host = start().await;
    let task = Uuid::new_v4();
    let marker = host
        .state
        .path()
        .join(format!("steam-deployment-data/locks/native-{task}"));
    std::fs::write(&marker, []).unwrap();
    host.reconcile(1, task).await;
    let (code, message) = host
        .settled_after_snapshot(1, task, TaskState::OutcomeUnknown, "deployment.run")
        .await;
    assert!(matches!(code, CallCode::Unavailable) && message.contains("保留占用"));
    assert!(marker.is_file());
    host.finish().await;
}

#[tokio::test]
async fn reload_during_preflight_does_not_start_or_replay_a_stale_task() {
    let mut host = start().await;
    let mut legacy = ready();
    legacy
        .as_object_mut()
        .unwrap()
        .remove("disableSteamcmdSelfUpdate");
    host.call(
        1,
        "branches.list",
        json!({"appId":"896660"}),
        Some(Uuid::new_v4()),
    )
    .await;
    let (stream, _) = host.open("preflight").await;
    host.event(stream, legacy.clone()).await;
    assert!(
        host.settled(1)
            .await
            .unwrap_err()
            .1
            .starts_with("[STEAM_SELF_UPDATE_UNSUPPORTED]")
    );
    host.call(
        2,
        "branches.list",
        json!({"appId":"896660"}),
        Some(Uuid::new_v4()),
    )
    .await;
    let (stream, _) = host.open("preflight").await;
    std::fs::write(
        host.state.path().join("steam.json"),
        br#"{"disableSteamcmdSelfUpdate":false}"#,
    )
    .unwrap();
    host.write(&HostFrame::Reload { sequence: 3 }).await;
    assert!(matches!(
        host.significant().await,
        WorkerFrame::Reloaded {
            sequence: 3,
            error: None
        }
    ));
    host.event(stream, ready()).await;
    assert!(
        host.settled(2)
            .await
            .unwrap_err()
            .1
            .starts_with("[STEAM_CONFIG_CHANGED]")
    );
    let (run, params) = host
        .inspect(4, Uuid::new_v4(), json!({"appId":"896660"}), legacy)
        .await;
    assert!(params.get("disableSteamcmdSelfUpdate").is_none());
    host.event(run, json!({"type":"started"})).await;
    host.event(run, json!({"type":"exited","code":118})).await;
    host.event(run, json!({"type":"cleaned"})).await;
    assert!(
        host.settled(4)
            .await
            .unwrap_err()
            .1
            .starts_with("[STEAM_CONFIG_CONFLICT]")
    );
    assert!(host.transients().is_empty());
    host.finish().await;
}

#[tokio::test]
async fn branch_listing_inspects_anonymously_and_removes_its_transient_directory() {
    let mut host = start().await;
    let task = Uuid::new_v4();
    let (run, params) = host
        .inspect(1, task, json!({"appId":"896660"}), ready())
        .await;
    assert_eq!(
        params["stage"],
        json!({"stage":"inspectAppInfo","appId":896660})
    );
    assert_eq!(params["taskId"], json!(task));
    assert!(params["accountId"].is_null() && params["loginName"].is_null());
    let nonce = params["nonce"].as_str().unwrap().to_owned();
    assert!(host.transient(&nonce).is_dir());
    host.event(run, json!({"type":"started"})).await;
    host.data(run, PRINT.as_bytes()).await;
    host.event(run, json!({"type":"exited","code":0})).await;
    host.event(run, json!({"type":"cleaned"})).await;
    let output = host.settled(1).await.unwrap();
    assert_eq!(output["appId"], json!("896660"));
    assert_eq!(output["available"], json!(true));
    assert_eq!(output["publicBuildId"], json!("15063060"));
    assert_eq!(
        output["branches"],
        json!([
            {"name":"public","buildId":"15063060","description":"\"Stable\" release","timeUpdated":1725514950,"licenseRequired":false},
            {"name":"experimental-1","buildId":"15200000","description":"","licenseRequired":true}
        ])
    );
    assert_eq!(output.as_object().unwrap().len(), 4);
    assert!(!host.transient(&nonce).exists());
    assert!(host.transients().is_empty());
    host.finish().await;
}

#[tokio::test]
async fn branch_listing_reports_unavailable_apps_failed_processes_and_oversized_data() {
    let mut host = start().await;
    let (run, params) = host
        .inspect(
            1,
            Uuid::new_v4(),
            json!({"appId":"232250","environment":{}}),
            ready(),
        )
        .await;
    let nonce = params["nonce"].as_str().unwrap().to_owned();
    host.event(run, json!({"type":"started"})).await;
    host.data(
        run,
        b"\"232250\"\r\n{\r\n\t\"common\"\r\n\t{\r\n\t}\r\n}\r\n",
    )
    .await;
    host.event(run, json!({"type":"exited","code":0})).await;
    host.event(run, json!({"type":"cleaned"})).await;
    let output = host.settled(1).await.unwrap();
    assert_eq!(
        output,
        json!({"appId":"232250","available":false,"reason":"anonymousAppInfoDenied","branches":[]})
    );
    assert!(!host.transient(&nonce).exists());

    let (run, _) = host
        .inspect(2, Uuid::new_v4(), json!({"appId":"232250"}), ready())
        .await;
    host.event(run, json!({"type":"started"})).await;
    host.data(
        run,
        b"Connecting anonymously to Steam Public...FAILED (No Connection)\r\n",
    )
    .await;
    host.event(run, json!({"type":"exited","code":7})).await;
    host.event(run, json!({"type":"cleaned"})).await;
    let (code, message) = host.settled(2).await.unwrap_err();
    assert!(matches!(code, CallCode::Unavailable));
    assert!(
        message.starts_with("[STEAM_CONNECTION_FAILED]"),
        "{message}"
    );
    assert!(host.transients().is_empty());

    let (run, _) = host
        .inspect(3, Uuid::new_v4(), json!({"appId":"232250"}), ready())
        .await;
    // 子树远超 64 KiB 时不能把半截列表当成结果。
    let mut oversized = String::from("\"232250\"\n{\n\t\"depots\"\n\t{\n\t\t\"branches\"\n\t\t{\n");
    for index in 0..3000 {
        oversized.push_str(&format!(
            "\t\t\t\"branch-{index}\"\n\t\t\t{{\n\t\t\t\t\"buildid\"\t\t\t\"{index}\"\n\t\t\t\t\"description\"\t\t\t\"{}\"\n\t\t\t}}\n",
            "d".repeat(64)
        ));
    }
    oversized.push_str("\t\t}\n\t}\n}\n");
    assert!(oversized.len() > 64 * 1024);
    host.event(run, json!({"type":"started"})).await;
    host.data(run, oversized.as_bytes()).await;
    host.event(run, json!({"type":"exited","code":0})).await;
    host.event(run, json!({"type":"cleaned"})).await;
    let (code, message) = host.settled(3).await.unwrap_err();
    assert!(matches!(code, CallCode::Unavailable));
    assert!(
        message.starts_with("[STEAM_BRANCH_LIST_OVERFLOW]"),
        "{message}"
    );
    assert!(host.transients().is_empty());
    host.finish().await;
}

#[tokio::test]
async fn branch_listing_requires_inspection_support_and_a_local_image() {
    let mut host = start().await;
    // process.docker 0.2.11 及更早版本（如 0.2.8）的回执只有预取能力。
    let legacy = json!({"imageId":image_id(),"image":IMAGE,"prefetchAppInfo":true});
    let task = Uuid::new_v4();
    host.call(1, "branches.list", json!({"appId":"896660"}), Some(task))
        .await;
    let (preflight, _) = host.open("preflight").await;
    host.event(preflight, legacy.clone()).await;
    let (code, message) = host.settled(1).await.unwrap_err();
    assert!(matches!(code, CallCode::Unavailable));
    assert!(
        message.contains("process.docker 更新至 0.2.13 或更高版本"),
        "{message}"
    );
    assert!(host.transients().is_empty());

    // 镜像缺失时同样不会启动 helper。
    let mut missing = ready();
    missing["imageId"] = Value::Null;
    host.call(
        2,
        "branches.list",
        json!({"appId":"896660"}),
        Some(Uuid::new_v4()),
    )
    .await;
    let (preflight, _) = host.open("preflight").await;
    host.event(preflight, missing).await;
    let (code, message) = host.settled(2).await.unwrap_err();
    assert!(matches!(code, CallCode::Unavailable));
    assert!(message.starts_with("[STEAM_IMAGE_MISSING]"), "{message}");

    // 环境查询把旧 helper 缺失的能力报告为 false，而不是拒绝整个环境。
    host.call(3, "environment.get", json!({}), None).await;
    let (preflight, _) = host.open("preflight").await;
    host.event(preflight, legacy).await;
    let environment = host.settled(3).await.unwrap();
    assert_eq!(environment["ready"], json!(false));
    assert_eq!(environment["disableSteamcmdSelfUpdate"], true);
    assert_eq!(environment["steamcmdProblem"], "selfUpdateUnsupported");
    assert_eq!(environment["rootLayout"], json!(false));
    assert_eq!(environment["inspectAppInfo"], json!(false));
    assert_eq!(environment["betaBranch"], json!(false));
    host.call(4, "environment.get", json!({}), None).await;
    let (preflight, _) = host.open("preflight").await;
    host.event(preflight, ready()).await;
    let environment = host.settled(4).await.unwrap();
    assert_eq!(environment["rootLayout"], json!(false));
    assert_eq!(environment["inspectAppInfo"], json!(true));
    assert_eq!(environment["betaBranch"], json!(true));
    assert!(host.transients().is_empty());
    host.finish().await;
}

#[tokio::test]
async fn steam_layout_rechecks_the_helper_before_creating_or_clearing_a_directory() {
    let mut host = start().await;
    host.call(1, "environment.get", json!({}), None).await;
    let (stream, _) = host.open("preflight").await;
    let mut current = ready();
    current["rootLayout"] = json!(true);
    host.event(stream, current).await;
    assert_eq!(host.settled(1).await.unwrap()["rootLayout"], true);
    let home = tempfile::tempdir().unwrap();
    let dir = home.path().join("game");
    for (sequence, capability) in [(2, None), (3, Some(json!(false))), (4, Some(json!("true")))] {
        let task = Uuid::new_v4();
        host.call(sequence, "deployment.run", json!({"game":{"action":"install","appId":"896660","directory":dir,"directoryLayout":"root"},"environment":{},"login":{"mode":"anonymous"}}), Some(task)).await;
        let WorkerFrame::BridgeOpen {
            provider_id,
            stream_id,
            operation,
            params,
            ..
        } = host.significant().await
        else {
            panic!("未核对当前 helper")
        };
        assert_eq!(provider_id, "process.docker");
        assert_eq!(operation, "check");
        assert_eq!(params["directoryLayout"], "root");
        let mut old = json!({"safe":true,"prefetchAppInfo":true,"betaBranch":true});
        if let Some(value) = capability {
            old["rootLayout"] = value;
        }
        host.event(stream_id, old).await;
        let (code, message) = host.settled(sequence).await.unwrap_err();
        assert!(matches!(code, CallCode::Unavailable) && message.contains("0.2.17"));
        assert!(!dir.exists() && host.transients().is_empty());
        assert!(
            gsm_steam_maintenance::Store::new(host.state.path())
                .lock()
                .unwrap()
                .is_empty()
        );
    }
    host.finish().await;
}

#[tokio::test]
async fn cancelled_branch_listing_stops_the_original_helper_and_reports_cancelled() {
    for graceful in [true, false] {
        let mut host = start().await;
        let task = Uuid::new_v4();
        let (run, params) = host
            .inspect(1, task, json!({"appId":"896660"}), ready())
            .await;
        let nonce = params["nonce"].as_str().unwrap().to_owned();
        assert!(host.transient(&nonce).is_dir());
        host.event(run, json!({"type":"started"})).await;
        host.data(run, b"Connecting anonymously to Steam Public...OK\r\n")
            .await;
        host.write(&HostFrame::TaskCancel {
            sequence: 1,
            task_id: task.to_string(),
            generation: 1,
        })
        .await;
        // 协作取消只向原 helper 发控制事件，不另起 helper。
        assert_eq!(
            serde_json::to_value(host.outgoing(run).await).unwrap(),
            json!({"kind":"event","value":{"type":"cancel"}})
        );
        if graceful {
            host.event(run, json!({"type":"exited","code":1})).await;
            host.event(run, json!({"type":"cleaned"})).await;
        } else {
            // 原流异常终止时改走按 nonce 的清理核对。
            close_stream(&mut host, run).await;
            let (reconcile, params) = host.open("reconcile").await;
            assert_eq!(Value::Object(params), json!({"nonce":nonce}));
            host.event(reconcile, json!({"type":"cleaned"})).await;
        }
        let (code, message) = host.settled(1).await.unwrap_err();
        assert!(matches!(code, CallCode::Cancelled));
        assert!(message.is_empty(), "{message}");
        assert!(!host.transient(&nonce).exists());
        host.finish().await;
    }
}

#[tokio::test]
async fn branch_submit_rejects_bad_input_and_queues_a_persistent_host_task() {
    let mut host = start().await;
    // 同步入口只做参数校验；非法输入不会登记任务，也不会打开桥接流。
    for (sequence, input) in [
        (1, json!({"appId":"0"})),
        (2, json!({"appId":"01"})),
        (3, json!({"appId":"1 +quit"})),
        (4, json!({})),
        (5, json!({"appId":"896660","branch":"public"})),
    ] {
        host.call(sequence, "branches.submit", input, None).await;
        let (code, _) = host.settled(sequence).await.unwrap_err();
        assert!(matches!(code, CallCode::InvalidArgument), "{sequence}");
    }
    host.call(6, "branches.submit", json!({"appId":"896660"}), None)
        .await;
    let WorkerFrame::TaskRequest {
        sequence,
        request:
            TaskRequest::Submit {
                action,
                request_id,
                input,
            },
    } = host.next().await
    else {
        panic!("branches.submit 必须登记宿主持久任务")
    };
    // 任务请求使用插件自己的序号，与调用序号无关；这是本 Worker 的第一个任务请求。
    assert_eq!(sequence, 1);
    assert_eq!(action, "branches.list");
    assert_eq!(request_id, "fixture-6");
    assert_eq!(
        Value::Object(input),
        json!({"appId":"896660","environment":{"steamcmdDirectory":null}})
    );
    let snapshot = TaskSnapshot {
        task_id: Uuid::new_v4().to_string(),
        plugin_id: "steam.deployment".into(),
        action: "branches.list".into(),
        request_id: "fixture-6".into(),
        state: TaskState::Queued,
        created_at_ms: 0,
        updated_at_ms: 0,
        plugin_version: env!("CARGO_PKG_VERSION").into(),
        generation: None,
        output: None,
        error: None,
        cancellation_requested: None,
    };
    host.write(&HostFrame::TaskReply {
        sequence,
        result: Ok(snapshot.clone()),
    })
    .await;
    assert_eq!(host.settled(6).await.unwrap(), json!({"task":snapshot}));
    assert!(host.transients().is_empty());
    host.finish().await;
}

/// 模拟 Windows 控制台：超过列宽的行被硬折行，行尾附带清行序列；原有换行保持不变。
fn wrap(text: &str, width: usize) -> String {
    let mut wrapped = String::new();
    for piece in text.split_inclusive('\n') {
        let body = piece.strip_suffix('\n').unwrap_or(piece);
        let (body, cr) = match body.strip_suffix('\r') {
            Some(rest) => (rest, "\r"),
            None => (body, ""),
        };
        let chars: Vec<char> = body.chars().collect();
        for (index, row) in chars.chunks(width).enumerate() {
            if index > 0 {
                wrapped.push_str("\r\n\x1b[K");
            }
            wrapped.extend(row.iter());
        }
        wrapped.push_str(cr);
        if piece.ends_with('\n') {
            wrapped.push('\n');
        }
    }
    wrapped
}

#[tokio::test]
async fn branch_listing_survives_console_wrapping_of_long_metadata_lines() {
    let mut host = start().await;
    let (run, _) = host
        .inspect(1, Uuid::new_v4(), json!({"appId":"896660"}), ready())
        .await;
    // 长描述里带有 SteamCMD 的失败关键字，折行后的续行不能被当成进程失败，也不能挤掉后续字段。
    let description = format!(
        "{} FAILED (No Connection) {}",
        "very long description ".repeat(8),
        "ERROR! Failed (Invalid Password)"
    );
    let text = PRINT.replace("\\\"Stable\\\" release", &description);
    assert!(text.contains(&description));
    // 原始输出每行都不超过列宽；只有加长后的描述行被折成两行。
    let wrapped = wrap(&text, 160);
    assert_eq!(wrap(PRINT, 160), PRINT);
    assert_eq!(wrapped.matches("\r\n\x1b[K").count(), 1);
    host.event(run, json!({"type":"started"})).await;
    host.data(run, wrapped.as_bytes()).await;
    host.event(run, json!({"type":"exited","code":0})).await;
    host.event(run, json!({"type":"cleaned"})).await;
    let output = host.settled(1).await.unwrap();
    assert_eq!(output["available"], json!(true));
    assert_eq!(output["branches"][0]["name"], json!("public"));
    assert_eq!(output["branches"][0]["description"], json!(description));
    assert_eq!(output["branches"][0]["timeUpdated"], json!(1725514950));
    assert_eq!(output["branches"][0]["licenseRequired"], json!(false));
    assert_eq!(output["branches"][1]["name"], json!("experimental-1"));
    assert!(host.transients().is_empty());
    host.finish().await;
}

#[tokio::test]
async fn branch_listing_reports_real_error_after_unclosed_metadata_block() {
    let mut host = start().await;
    let (run, params) = host
        .inspect(1, Uuid::new_v4(), json!({"appId":"896660"}), ready())
        .await;
    let nonce = params["nonce"].as_str().unwrap().to_owned();
    host.event(run, json!({"type":"started"})).await;
    host.data(
        run,
        b"\"896660\"\r\n{\r\nERROR! Failed to install app '896660' (No subscription)\r\n",
    )
    .await;
    host.event(run, json!({"type":"exited","code":0})).await;
    host.event(run, json!({"type":"cleaned"})).await;
    let (code, message) = host.settled(1).await.unwrap_err();
    assert!(matches!(code, CallCode::Unavailable));
    assert!(
        message.starts_with("[STEAM_BRANCH_LIST_FAILED]"),
        "{message}"
    );
    assert!(!host.transient(&nonce).exists());
    assert!(host.transients().is_empty());
    host.finish().await;
}

#[tokio::test]
async fn branch_listing_stream_interruption_clears_transient_only_when_reconcile_confirms() {
    let mut host = start().await;

    // 读流中断后 reconcile 确认 helper 已清理 → Unavailable 且删除 transient 目录。
    let (run, params) = host
        .inspect(1, Uuid::new_v4(), json!({"appId":"896660"}), ready())
        .await;
    let cleaned_nonce = params["nonce"].as_str().unwrap().to_owned();
    assert!(host.transient(&cleaned_nonce).is_dir());
    host.event(run, json!({"type":"started"})).await;
    close_stream(&mut host, run).await;
    let (reconcile, params) = host.open("reconcile").await;
    assert_eq!(Value::Object(params), json!({"nonce":cleaned_nonce}));
    host.event(reconcile, json!({"type":"cleaned"})).await;
    let (code, message) = host.settled(1).await.unwrap_err();
    assert!(matches!(code, CallCode::Unavailable));
    assert!(
        message.starts_with("[STEAM_BRANCH_LIST_FAILED]"),
        "{message}"
    );
    assert!(!host.transient(&cleaned_nonce).exists());
    assert!(host.transients().is_empty());

    // 读流中断后 reconcile 未确认清理 → OutcomeUnknown 且保留 transient 目录。
    let (run, params) = host
        .inspect(2, Uuid::new_v4(), json!({"appId":"896660"}), ready())
        .await;
    let retained_nonce = params["nonce"].as_str().unwrap().to_owned();
    assert!(host.transient(&retained_nonce).is_dir());
    host.event(run, json!({"type":"started"})).await;
    close_stream(&mut host, run).await;
    let (reconcile, params) = host.open("reconcile").await;
    assert_eq!(Value::Object(params), json!({"nonce":retained_nonce}));
    close_stream(&mut host, reconcile).await;
    let (code, _) = host.settled(2).await.unwrap_err();
    assert!(matches!(code, CallCode::OutcomeUnknown));
    assert!(host.transient(&retained_nonce).is_dir());
    host.finish().await;
}

#[tokio::test]
async fn cancelled_branch_listing_during_preflight_returns_cancelled_immediately() {
    let mut host = start().await;
    let task = Uuid::new_v4();
    host.call(1, "branches.list", json!({"appId":"896660"}), Some(task))
        .await;
    let (_preflight, params) = host.open("preflight").await;
    assert!(params.is_empty());
    host.write(&HostFrame::TaskCancel {
        sequence: 1,
        task_id: task.to_string(),
        generation: 1,
    })
    .await;
    let (code, message) = host.settled(1).await.unwrap_err();
    assert!(matches!(code, CallCode::Cancelled));
    assert!(message.is_empty(), "{message}");
    assert!(host.transients().is_empty());
    host.finish().await;
}

/// 断流且首次 stop 未确认的分支查询：临时目录保留，之后由 `operation.reconcile` 精确清理。
#[tokio::test]
async fn delayed_reconcile_clears_only_the_original_transient_and_is_repeatable() {
    let mut host = start().await;
    let mut retained = Vec::new();
    for sequence in 1..=2 {
        let task = Uuid::new_v4();
        let (run, params) = host
            .inspect(sequence, task, json!({"appId":"896660"}), ready())
            .await;
        let nonce = params["nonce"].as_str().unwrap().to_owned();
        host.event(run, json!({"type":"started"})).await;
        close_stream(&mut host, run).await;
        let (reconcile, params) = host.open("reconcile").await;
        assert_eq!(Value::Object(params), json!({"nonce":nonce}));
        // 首次 stop 未确认：OutcomeUnknown，目录保留等待之后核对。
        close_stream(&mut host, reconcile).await;
        let (code, _) = host.settled(sequence).await.unwrap_err();
        assert!(matches!(code, CallCode::OutcomeUnknown));
        assert!(host.transient(&nonce).is_dir());
        retained.push((task, nonce));
    }
    let (first, first_nonce) = retained[0].clone();
    let (second, second_nonce) = retained[1].clone();
    assert_ne!(first_nonce, second_nonce);

    // 1) 原任务不是结果未知：拒绝核对，不打开桥接流，也不触碰目录。
    host.reconcile(3, first).await;
    let (code, message) = host
        .settled_after_snapshot(3, first, TaskState::Succeeded, "branches.list")
        .await;
    assert!(matches!(code, CallCode::InvalidArgument), "{message}");
    assert!(host.transient(&first_nonce).is_dir() && host.transient(&second_nonce).is_dir());

    // 2) helper 未确认清理：OutcomeUnknown，目录仍保留。
    host.reconcile(4, first).await;
    let (stream, params) = host
        .open_task_reconcile(first, TaskState::OutcomeUnknown, "branches.list")
        .await;
    assert_eq!(Value::Object(params), json!({"taskId":first}));
    close_stream(&mut host, stream).await;
    let (code, _) = host.settled(4).await.unwrap_err();
    assert!(matches!(code, CallCode::OutcomeUnknown));
    assert!(host.transient(&first_nonce).is_dir());

    // 3) 延迟收到 cleaned：只清理原任务的 transient，另一任务的目录不受影响。
    host.reconcile(5, first).await;
    let (stream, _) = host
        .open_task_reconcile(first, TaskState::OutcomeUnknown, "branches.list")
        .await;
    host.event(stream, json!({"type":"cleaned"})).await;
    let output = host.settled(5).await.unwrap();
    assert_eq!(output["helperCleaned"], json!(true));
    assert_eq!(output["leaseReleased"], json!(false));
    assert_eq!(output["originalTaskId"], json!(first));
    assert_eq!(output["originalOutcome"], json!("outcomeUnknown"));
    assert!(!host.transient(&first_nonce).exists());
    assert!(host.transient(&second_nonce).is_dir());
    assert_eq!(
        host.transients(),
        vec![std::ffi::OsString::from(&second_nonce)]
    );

    // 4) 重复核对幂等：目录已不存在时仍报告已清理。
    host.reconcile(6, first).await;
    let (stream, _) = host
        .open_task_reconcile(first, TaskState::OutcomeUnknown, "branches.list")
        .await;
    host.event(stream, json!({"type":"cleaned"})).await;
    assert_eq!(host.settled(6).await.unwrap()["helperCleaned"], json!(true));
    assert_eq!(
        host.transients(),
        vec![std::ffi::OsString::from(&second_nonce)]
    );

    // 5) 其他未知任务（部署）的核对不触碰分支查询的临时目录。
    let deployment = Uuid::new_v4();
    host.reconcile(7, deployment).await;
    let (stream, _) = host
        .open_task_reconcile(deployment, TaskState::OutcomeUnknown, "deployment.run")
        .await;
    host.event(stream, json!({"type":"cleaned"})).await;
    assert_eq!(host.settled(7).await.unwrap()["helperCleaned"], json!(true));
    assert!(host.transient(&second_nonce).is_dir());

    // 6) 清理失败（原目录位置被非目录对象占据）：报告 OutcomeUnknown，可在修复后重试。
    let blocked = host.transient(&second_nonce);
    std::fs::remove_dir(&blocked).unwrap();
    std::fs::write(&blocked, b"fixture").unwrap();
    host.reconcile(8, second).await;
    let (stream, _) = host
        .open_task_reconcile(second, TaskState::OutcomeUnknown, "branches.list")
        .await;
    host.event(stream, json!({"type":"cleaned"})).await;
    let (code, _) = host.settled(8).await.unwrap_err();
    assert!(matches!(code, CallCode::OutcomeUnknown));
    assert!(blocked.is_file());
    std::fs::remove_file(&blocked).unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::create_dir(&blocked).unwrap();
        std::fs::set_permissions(&blocked, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    host.reconcile(9, second).await;
    let (stream, _) = host
        .open_task_reconcile(second, TaskState::OutcomeUnknown, "branches.list")
        .await;
    host.event(stream, json!({"type":"cleaned"})).await;
    assert_eq!(host.settled(9).await.unwrap()["helperCleaned"], json!(true));
    assert!(host.transients().is_empty());
    host.finish().await;
}

#[tokio::test]
async fn reconcile_rejects_a_task_that_is_not_its_own_or_without_a_task() {
    let mut host = start().await;
    let original = Uuid::new_v4();
    // 核对必须由宿主持久任务派发。
    host.call(10, "operation.reconcile", json!({"taskId":original}), None)
        .await;
    let (code, _) = host.settled(10).await.unwrap_err();
    assert!(matches!(code, CallCode::InvalidArgument));
    // 不能核对当前核对任务自身。
    host.write(&HostFrame::Call {
        sequence: 11,
        request_id: "fixture-11".into(),
        action: "operation.reconcile".into(),
        input: object(json!({"taskId":original})),
        task_id: Some(original.to_string()),
        task_generation: None,
    })
    .await;
    let (code, message) = host
        .settled_after_snapshot(11, original, TaskState::OutcomeUnknown, "branches.list")
        .await;
    assert!(matches!(code, CallCode::InvalidArgument), "{message}");
    assert!(host.transients().is_empty());
    host.finish().await;
}

async fn close_stream(host: &mut Host, stream: u64) {
    host.packet(
        stream,
        BridgePacket::Close {
            error: Some(gsm_plugin_sdk::BridgeError::new("unavailable", "fixture")),
        },
    )
    .await;
}
