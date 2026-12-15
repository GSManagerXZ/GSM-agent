//! 使用临时节点状态与 SDK 帧驱动真实 Worker。只有显式忽略的隔离验收使用 Docker。
#[cfg(target_os = "linux")]
#[path = "fixtures/engine.rs"]
mod engine;

#[cfg(target_os = "linux")]
#[tokio::test]
#[ignore = "仅限指定独立 Engine、临时身份和两批已验签插件的隔离目录"]
async fn real_engine_offline() -> anyhow::Result<()> {
    engine::run().await
}
use gsm_plugin_sdk::*;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::{Cursor, Write},
    process::Stdio,
    time::Duration,
};
use tokio::{
    process::{ChildStdin, Command},
    time::timeout,
};
use uuid::Uuid;

fn object(v: Value) -> Object {
    v.as_object().unwrap().clone()
}
fn event(v: Value) -> BridgePacket {
    BridgePacket::Event { value: object(v) }
}
async fn packet(input: &mut ChildStdin, stream_id: u64, packet: BridgePacket) {
    write_frame(
        input,
        &HostFrame::BridgePacket {
            stream_id,
            side: BridgeSide::Consumer,
            packet,
        },
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn worker_checks_original_task_and_recovers_without_second_download() {
    exercise(false).await;
}

#[cfg(target_os = "linux")]
#[tokio::test]
#[ignore = "仅在独立 Linux 测试环境以 root 创建两种真实凭据的临时夹具"]
async fn docker_worker_can_only_stage_outside_existing_root_owned_mods() {
    assert_eq!(unsafe { libc::geteuid() }, 0);
    exercise(true).await;
}

async fn exercise(docker: bool) {
    let node = tempfile::tempdir().unwrap();
    let directory = node.path().join("game");
    fs::create_dir(&directory).unwrap();
    fs::write(directory.join("server.jar"), b"server").unwrap();
    let deployment = Uuid::new_v4();
    let instance = Uuid::new_v4();
    let install = Uuid::new_v4();
    let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
    zip.start_file("fabric.mod.json", zip::write::SimpleFileOptions::default())
        .unwrap();
    zip.write_all(br#"{"id":"fixture"}"#).unwrap();
    let bytes = zip.finish().unwrap().into_inner();
    let digest = hex::encode(Sha256::digest(&bytes));
    let mode = if docker { "docker" } else { "pty" };
    let target = json!({"instanceId":instance,"deploymentTaskId":deployment,"mode":mode,"revision":"2","directory":directory,"core":"fabric","minecraftVersion":"1.21.1","build":"0.16.1"});
    let mut record = json!({"taskId":deployment,"directory":directory,"core":"fabric","minecraftVersion":"1.21.1","build":"0.16.1","javaMajor":21,"javaProgram":"java","status":"deployed","eula":"accepted","serverProperties":"written","updatedAtMs":1,"artifact":{"file":"server.jar","size":6,"sha256":hex::encode(Sha256::digest(b"server"))},"template":{"input":{"config":{"program":"java","args":["-jar","server.jar"]}}}});
    if docker {
        record["runtime"] = json!({"kind":"image","engineId":"fixture","expectedImageId":format!("sha256:{}","a".repeat(64))});
        record["template"]["input"]["config"]["args"] = json!(["java21", "-jar", "server.jar"]);
    }
    let key = directory.to_str().unwrap();
    let key = if cfg!(windows) {
        key.replace('\\', "/").to_lowercase()
    } else {
        key.into()
    };
    let state = node.path().join("minecraft-deployment-data/deployments");
    fs::create_dir_all(&state).unwrap();
    fs::write(
        state.join(format!("{}.json", hex::encode(Sha256::digest(key)))),
        record.to_string(),
    )
    .unwrap();
    let mut worker = Command::new(env!("CARGO_BIN_EXE_gsm-plugin-minecraft-deployment"));
    #[cfg(target_os = "linux")]
    if docker {
        use std::os::unix::fs::{PermissionsExt, chown};
        fs::create_dir(directory.join("mods")).unwrap();
        for path in [directory.clone(), directory.join("mods"), state.clone()] {
            fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
        }
        for path in [node.path(), state.parent().unwrap()] {
            chown(path, Some(65534), Some(65534)).unwrap();
        }
        worker.uid(65534).gid(65534);
    }
    let mut child = worker
        .env("GSM_NODE_STATE_DIRECTORY", node.path())
        .env("GSM_PLUGIN_CONFIG_PATH", node.path().join("config.json"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    let mut output = child.stdout.take().unwrap();
    write_frame(
        &mut input,
        &HostFrame::Hello {
            ipc_major: IPC_MAJOR,
            task_protocol: TASK_PROTOCOL,
            stream_protocol: 0,
            reload_protocol: 0,
            bridge_protocol: BRIDGE_PROTOCOL,
            task_progress_protocol: TASK_PROGRESS_PROTOCOL,
            task_cancel_protocol: TASK_CANCEL_PROTOCOL,
        },
    )
    .await
    .unwrap();
    let WorkerFrame::Ready {
        async_actions,
        cooperative_actions,
        ..
    } = read_frame(&mut output).await.unwrap().unwrap()
    else {
        panic!("未就绪")
    };
    assert!(cooperative_actions.contains(&"mods.install".into()));
    let mut downloads = 0;
    let mut publications = 0;
    let mut result = Value::Null;
    for (i, action) in [
        "mods.list",
        "mods.prepare",
        "mods.install",
        "mods.reconcile",
        "mods.list",
        "mods.prepare",
        "mods.install",
    ]
    .into_iter()
    .enumerate()
    {
        let seq = i as u64 + 1;
        let task = if seq == 3 { install } else { Uuid::new_v4() };
        let value = match action {
            "mods.list" => json!({"target":target}),
            "mods.prepare" => {
                json!({"target":target,"snapshot":result["snapshot"],"requestId":format!("req-{}",seq+1),"url":"https://cdn.invalid/example.jar?private=secret","file":{"source":"modrinth","projectId":"proj","versionId":"ver","fileId":"file","name":"sample.jar","size":bytes.len() as f64,"algorithm":"sha256","digest":digest,"minecraftVersion":"1.21.1","loader":"fabric","serverSide":true,"required":[],"conflicts":[]}})
            }
            "mods.install" => json!({"ticketId":result["ticketId"]}),
            _ => json!({"requestId":"req-3","taskId":install}),
        };
        write_frame(
            &mut input,
            &HostFrame::Call {
                sequence: seq,
                action: action.into(),
                request_id: format!("req-{seq}"),
                input: object(value),
                task_id: async_actions
                    .iter()
                    .any(|a| a == action)
                    .then(|| task.to_string()),
                task_generation: (action == "mods.install").then_some(1),
            },
        )
        .await
        .unwrap();
        loop {
            match timeout(Duration::from_secs(10), read_frame(&mut output))
                .await
                .unwrap()
                .unwrap()
                .unwrap()
            {
                WorkerFrame::TaskRequest {
                    sequence,
                    request: TaskRequest::Get { task_id },
                } => {
                    let deploy = task_id == deployment.to_string();
                    assert!(deploy || task_id == install.to_string());
                    let mut receipt = record.clone();
                    receipt["instanceTemplate"] = record["template"].clone();
                    write_frame(
                        &mut input,
                        &HostFrame::TaskReply {
                            sequence,
                            result: Ok(TaskSnapshot {
                                task_id,
                                plugin_id: "minecraft.deployment".into(),
                                action: if deploy {
                                    "deployment.run"
                                } else {
                                    "mods.install"
                                }
                                .into(),
                                request_id: "req-3".into(),
                                state: if deploy {
                                    TaskState::Succeeded
                                } else {
                                    TaskState::OutcomeUnknown
                                },
                                created_at_ms: 1,
                                updated_at_ms: 1,
                                plugin_version: "0.2.0".into(),
                                generation: Some(1),
                                output: deploy.then(|| object(receipt)),
                                error: None,
                                cancellation_requested: None,
                            }),
                        },
                    )
                    .await
                    .unwrap();
                }
                WorkerFrame::BridgeOpen {
                    stream_id,
                    provider_id,
                    operation,
                    params,
                    ..
                } => {
                    if operation == "check" {
                        assert_eq!(params["taskId"], task.to_string());
                        if provider_id
                            == if docker {
                                "process.docker"
                            } else {
                                "process.native"
                            }
                        {
                            assert_eq!(params["minecraft"]["mode"], mode);
                            assert_eq!(params["instanceId"], instance.to_string());
                        }
                        packet(
                            &mut input,
                            stream_id,
                            event(
                                json!({"safe":true,"minecraftChecked":true,"modWriterBind":docker}),
                            ),
                        )
                        .await;
                    } else if operation == "minecraftRun" {
                        assert!(docker);
                        assert_eq!(provider_id, "process.docker");
                        assert_eq!(params["stage"], json!({"kind":"publishMod"}));
                        assert_eq!(params["taskId"], json!(install));
                        publications += 1;
                        let staging = state
                            .parent()
                            .unwrap()
                            .join("staging")
                            .join(install.to_string());
                        let input_file = staging.join("mod.jar");
                        assert!(fs::metadata(&input_file).unwrap().permissions().readonly());
                        assert_eq!(fs::read(&input_file).unwrap(), bytes);
                        let dest = directory.join("mods/sample.jar");
                        fs::write(&dest, &bytes).unwrap();
                        let nonce = &params["nonce"];
                        let helpers = node.path().join("minecraft-docker-helpers");
                        fs::create_dir(&helpers).unwrap();
                        fs::write(helpers.join(format!("{}.json",nonce.as_str().unwrap())),json!({"taskId":install,"nonce":nonce,"phase":"cleaned","minecraft":true}).to_string()).unwrap();
                        fs::write(staging.join("publication.json"),json!({"taskId":install,"nonce":nonce,"status":"published","identity":gsm_steam_maintenance::object_id(&dest).unwrap()}).to_string()).unwrap();
                        packet(&mut input,stream_id,event(json!({"taskId":install,"nonce":nonce,"expectedImageId":params["expectedImageId"],"engineId":"fixture","javaMajor":21,"cleaned":true,"exit":0}))).await;
                    } else {
                        downloads += 1;
                        assert_eq!(provider_id, "network.egress");
                        assert_eq!(operation, "download");
                        assert_eq!(params["protocol"], "publicHttps");
                        packet(&mut input,stream_id,event(json!({"type":"headers","protocol":"HTTP/2","status":200,"headers":[],"contentLength":bytes.len()}))).await;
                        packet(
                            &mut input,
                            stream_id,
                            BridgePacket::data(bytes.clone()).unwrap(),
                        )
                        .await;
                        packet(&mut input,stream_id,event(json!({"type":"transferComplete","phase":"downloading","bytesTransferred":bytes.len()}))).await;
                        packet(&mut input, stream_id, BridgePacket::Eof).await;
                    }
                    packet(&mut input, stream_id, BridgePacket::Close { error: None }).await;
                }
                WorkerFrame::TaskProgress { .. } | WorkerFrame::BridgePacket { .. } => (),
                WorkerFrame::Result { output, .. } => {
                    result = Value::Object(output);
                    break;
                }
                other => panic!("{action} 返回异常：{other:?}"),
            }
        }
        assert!(!result.to_string().contains("secret"));
        if matches!(seq, 3 | 4 | 7) {
            assert_eq!(result["status"], "installed", "{result}");
            assert_eq!(result["installed"]["sha256"], digest);
            assert_eq!(result["alreadyInstalled"], seq == 7);
        }
    }
    assert_eq!(downloads, 1);
    assert_eq!(publications, if docker { 1 } else { 0 });
    assert_eq!(fs::read(directory.join("mods/sample.jar")).unwrap(), bytes);
    assert_eq!(fs::read_dir(directory.join("mods")).unwrap().count(), 1);
    child.kill().await.unwrap();
}
