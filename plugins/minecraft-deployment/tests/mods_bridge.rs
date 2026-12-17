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

/// 一个端到端场景。`deployment` 为 `Some` 表示绑定本节点原部署记录（兼容既有模式）；
/// 为 `None` 表示实例没有本节点部署记录，按预设类型匹配加载器安装。
struct Scenario {
    docker: bool,
    deployment: Option<Uuid>,
    core: &'static str,
    folder: &'static str,
    descriptor: &'static str,
    descriptor_text: &'static str,
}

impl Scenario {
    fn bound(docker: bool) -> Self {
        Self {
            docker,
            deployment: Some(Uuid::new_v4()),
            core: "fabric",
            folder: "mods",
            descriptor: "fabric.mod.json",
            descriptor_text: r#"{"id":"fixture"}"#,
        }
    }
    fn standalone(docker: bool, core: &'static str, folder: &'static str) -> Self {
        let (descriptor, descriptor_text) = match folder {
            "plugins" => ("plugin.yml", "name: fixture"),
            _ => ("META-INF/neoforge.mods.toml", "modLoader=\"javafml\""),
        };
        Self {
            docker,
            deployment: None,
            core,
            folder,
            descriptor,
            descriptor_text,
        }
    }
    fn mode(&self) -> &'static str {
        if self.docker { "docker" } else { "pty" }
    }
}

#[tokio::test]
async fn worker_checks_original_task_and_recovers_without_second_download() {
    exercise(&Scenario::bound(false), false).await;
}

#[tokio::test]
async fn worker_installs_into_standalone_plugin_instances_without_deployment_records() {
    // 插件类加载器（purpur）没有本节点部署记录：不查部署任务，版本可在列举时省略、安装时必需。
    exercise(&Scenario::standalone(false, "purpur", "plugins"), false).await;
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn worker_installs_into_standalone_mod_instances_in_docker_without_deployment_records() {
    // 模组类加载器（neoforge）走 Docker 实例；Worker 能直接写入时不经过受管发布。
    exercise(&Scenario::standalone(true, "neoforge", "mods"), false).await;
}

#[cfg(target_os = "linux")]
#[tokio::test]
#[ignore = "仅在独立 Linux 测试环境以 root 创建两种真实凭据的临时夹具"]
async fn docker_worker_can_only_stage_outside_existing_root_owned_mods() {
    assert_eq!(unsafe { libc::geteuid() }, 0);
    exercise(&Scenario::bound(true), true).await;
    // 没有部署记录的受管发布：先查询实例镜像，再以实例镜像发布，不带 Java 主版本。
    exercise(&Scenario::standalone(true, "purpur", "plugins"), true).await;
}

/// `delegated`：Worker 降权运行且实例目录属于 root，只能经 Docker 受管发布。
async fn exercise(s: &Scenario, delegated: bool) {
    let docker = s.docker;
    assert!(!delegated || docker);
    let node = tempfile::tempdir().unwrap();
    let directory = node.path().join("game");
    fs::create_dir(&directory).unwrap();
    fs::write(directory.join("server.jar"), b"server").unwrap();
    let instance = Uuid::new_v4();
    let install = Uuid::new_v4();
    let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
    zip.start_file(s.descriptor, zip::write::SimpleFileOptions::default())
        .unwrap();
    zip.write_all(s.descriptor_text.as_bytes()).unwrap();
    let bytes = zip.finish().unwrap().into_inner();
    let digest = hex::encode(Sha256::digest(&bytes));
    let mode = s.mode();
    let mut target = json!({"instanceId":instance,"mode":mode,"revision":"2","directory":directory,"core":s.core,"minecraftVersion":"1.21.1"});
    if let Some(deployment) = s.deployment {
        target["deploymentTaskId"] = json!(deployment);
        target["build"] = json!("0.16.1");
    }
    // 部署记录只在绑定原部署任务时存在；独立实例目录下没有 deployments/*.json。
    let mut record = json!({"taskId":Uuid::new_v4(),"directory":directory,"core":"fabric","minecraftVersion":"1.21.1","build":"0.16.1","javaMajor":21,"javaProgram":"java","status":"deployed","eula":"accepted","serverProperties":"written","updatedAtMs":1,"artifact":{"file":"server.jar","size":6,"sha256":hex::encode(Sha256::digest(b"server"))},"template":{"input":{"config":{"program":"java","args":["-jar","server.jar"]}}}});
    if let Some(deployment) = s.deployment {
        record["taskId"] = json!(deployment);
    }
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
    if s.deployment.is_some() {
        fs::write(
            state.join(format!("{}.json", hex::encode(Sha256::digest(key)))),
            record.to_string(),
        )
        .unwrap();
    }
    let mut worker = Command::new(env!("CARGO_BIN_EXE_gsm-plugin-minecraft-deployment"));
    #[cfg(target_os = "linux")]
    if delegated {
        use std::os::unix::fs::{PermissionsExt, chown};
        fs::create_dir(directory.join(s.folder)).unwrap();
        for path in [directory.clone(), directory.join(s.folder), state.clone()] {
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
    let mut image_queries = 0;
    let mut result = Value::Null;
    // 独立实例先以不带版本的目标列举一次；其后各步与绑定原部署任务的场景相同。
    let standalone = s.deployment.is_none();
    let first_install = 3 + u64::from(standalone);
    let last = 7 + u64::from(standalone);
    let mut steps = vec![
        ("mods.list", json!({"target":target})),
        ("mods.prepare", Value::Null),
        ("mods.install", Value::Null),
        (
            "mods.reconcile",
            json!({"requestId":format!("req-{first_install}"),"taskId":install}),
        ),
        ("mods.list", json!({"target":target})),
        ("mods.prepare", Value::Null),
        ("mods.install", Value::Null),
    ];
    if standalone {
        let mut bare = target.clone();
        bare.as_object_mut().unwrap().remove("minecraftVersion");
        steps.insert(0, ("mods.list", json!({"target":bare})));
    }
    for (i, (action, mut value)) in steps.into_iter().enumerate() {
        let seq = i as u64 + 1;
        let task = if seq == first_install {
            install
        } else {
            Uuid::new_v4()
        };
        match action {
            "mods.prepare" => {
                value = json!({"target":target,"snapshot":result["snapshot"],"requestId":format!("req-{}",seq+1),"url":"https://cdn.invalid/example.jar?private=secret","file":{"source":"modrinth","projectId":"proj","versionId":"ver","fileId":"file","name":"sample.jar","size":bytes.len() as f64,"algorithm":"sha256","digest":digest,"minecraftVersion":"1.21.1","loader":s.core,"serverSide":true,"required":[],"conflicts":[]}});
            }
            "mods.install" => {
                value = json!({"ticketId":result["ticketId"]});
            }
            _ => {}
        }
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
                    let deploy = s.deployment.is_some_and(|d| d.to_string() == task_id);
                    assert!(
                        deploy || task_id == install.to_string(),
                        "独立实例不应查询部署任务：{task_id}"
                    );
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
                                request_id: format!("req-{first_install}"),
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
                        let owner = provider_id
                            == if docker {
                                "process.docker"
                            } else {
                                "process.native"
                            };
                        if owner {
                            assert_eq!(params["minecraft"]["mode"], mode);
                            assert_eq!(params["instanceId"], instance.to_string());
                            if s.deployment.is_some() {
                                assert_eq!(
                                    params["minecraft"]["program"],
                                    if docker { "java21" } else { "java" }
                                );
                            } else {
                                // 没有部署记录：只带运行方式，不核对启动定义。
                                assert!(params["minecraft"].get("program").is_none(), "{params:?}");
                                assert!(params["minecraft"].get("args").is_none(), "{params:?}");
                                assert_eq!(params["minecraft"]["folder"], s.folder, "{params:?}");
                            }
                        } else {
                            assert!(params["instanceId"].is_null());
                            assert!(params.get("minecraft").is_none());
                        }
                        packet(
                            &mut input,
                            stream_id,
                            event(
                                json!({"safe":true,"minecraftChecked":true,"modWriterBind":docker}),
                            ),
                        )
                        .await;
                    } else if operation == "minecraftImage" {
                        assert!(docker && s.deployment.is_none());
                        assert_eq!(provider_id, "process.docker");
                        assert_eq!(
                            Value::Object(params.clone()),
                            json!({"instanceId":instance,"revision":"2"})
                        );
                        image_queries += 1;
                        // 原容器以 root 运行，目标目录属于 root：发布身份 0:0。
                        packet(&mut input,stream_id,event(json!({"instanceId":instance,"engineId":"fixture","imageId":format!("sha256:{}","b".repeat(64)),"user":"0:0"}))).await;
                    } else if operation == "minecraftRun" {
                        assert!(docker);
                        assert_eq!(provider_id, "process.docker");
                        assert_eq!(params["stage"], json!({"kind":"publishMod"}));
                        assert_eq!(params["taskId"], json!(install));
                        if s.deployment.is_none() {
                            assert_eq!(
                                params["expectedImageId"],
                                format!("sha256:{}", "b".repeat(64))
                            );
                            assert_eq!(params["javaMajor"], Value::Null);
                        } else {
                            assert_eq!(
                                params["expectedImageId"],
                                format!("sha256:{}", "a".repeat(64))
                            );
                            assert_eq!(params["javaMajor"], 21);
                        }
                        publications += 1;
                        let staging = state
                            .parent()
                            .unwrap()
                            .join("staging")
                            .join(install.to_string());
                        let input_file = staging.join("mod.jar");
                        assert!(fs::metadata(&input_file).unwrap().permissions().readonly());
                        assert_eq!(fs::read(&input_file).unwrap(), bytes);
                        let dest = directory.join(s.folder).join("sample.jar");
                        fs::write(&dest, &bytes).unwrap();
                        let nonce = &params["nonce"];
                        let helpers = node.path().join("minecraft-docker-helpers");
                        fs::create_dir(&helpers).unwrap();
                        fs::write(helpers.join(format!("{}.json",nonce.as_str().unwrap())),json!({"taskId":install,"nonce":nonce,"phase":"cleaned","minecraft":true}).to_string()).unwrap();
                        fs::write(staging.join("publication.json"),json!({"taskId":install,"nonce":nonce,"status":"published","identity":gsm_steam_maintenance::object_id(&dest).unwrap()}).to_string()).unwrap();
                        packet(&mut input,stream_id,event(json!({"taskId":install,"nonce":nonce,"expectedImageId":params["expectedImageId"],"engineId":"fixture","javaMajor":params["javaMajor"],"cleaned":true,"exit":0}))).await;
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
        if action == "mods.list" {
            assert_eq!(result["folder"], s.folder, "{result}");
            assert_eq!(result["target"]["core"], s.core);
            assert_eq!(
                result["target"].get("deploymentTaskId").is_some(),
                !standalone
            );
        }
        if seq == first_install || seq == first_install + 1 || seq == last {
            assert_eq!(result["status"], "installed", "{result}");
            assert_eq!(result["installed"]["sha256"], digest);
            assert_eq!(result["alreadyInstalled"], seq == last);
        }
    }
    assert_eq!(downloads, 1);
    // 受管发布只出现在降权 Worker 无法直接写入目录时；没有部署记录时先查询实例镜像。
    assert_eq!(publications, usize::from(delegated));
    assert_eq!(image_queries, usize::from(delegated && standalone));
    assert_eq!(
        fs::read(directory.join(s.folder).join("sample.jar")).unwrap(),
        bytes
    );
    assert_eq!(fs::read_dir(directory.join(s.folder)).unwrap().count(), 1);
    child.kill().await.unwrap();
}
