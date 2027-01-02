//! 仅供隔离 Engine 和替身 SteamCMD：宿主调度及原生提供方为夹具，两个 Worker 来自待验收归档。
#![cfg(target_os = "linux")]

use anyhow::{Context, Result, bail, ensure};
use gsm_plugin_sdk::{
    BRIDGE_PROTOCOL, BridgePacket, BridgeSide, CallCode, HostFrame, IPC_MAJOR, RELOAD_PROTOCOL,
    STREAM_PROTOCOL, TASK_CANCEL_PROTOCOL, TASK_PROGRESS_PROTOCOL, TASK_PROTOCOL, TaskRequest,
    TaskSnapshot, TaskState, WorkerFrame, read_frame, write_frame,
};
use serde_json::{Value, json};
use std::{
    env, fs,
    os::unix::fs::{MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};
use tokio::{
    process::{Child, Command},
    sync::mpsc,
    time::timeout,
};
use uuid::Uuid;

const LAUNCHER: &str = "/usr/local/bin/gsm-run-game";
const GAME: &str = r#"set -eu
test "$PWD" = /data/server
test "$(id -u)" != 0
mountpoint -q /data
if [ "$1" = root ]; then
    awk '$5=="/data" && / - tmpfs /{a=1} $5=="/data/server"{b=1} END{exit !(a&&b)}' /proc/self/mountinfo
else
    ! mountpoint -q /data/server
fi
stat -c '%d:%i:%u:%g' . > qa-started
read -r line
test "$line" = stop
echo "$line" > qa-stopped"#;

struct Worker {
    child: Child,
    frames: mpsc::Receiver<WorkerFrame>,
    sequence: u64,
}

impl Worker {
    async fn start(state: &Path, key: &str, id: &str, expected: &str) -> Result<Self> {
        let mut child = Command::new(fs::canonicalize(env::var(key)?)?)
            .env_clear()
            .env("GSM_NODE_STATE_DIRECTORY", state)
            .env("GSM_PLUGIN_CONFIG_PATH", state.join(format!("{id}.json")))
            .current_dir(state)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .kill_on_drop(true)
            .spawn()?;
        let mut output = child.stdout.take().unwrap();
        let (tx, frames) = mpsc::channel(16);
        tokio::spawn(async move {
            while let Ok(Some(frame)) = read_frame(&mut output).await {
                if tx.send(frame).await.is_err() {
                    break;
                }
            }
        });
        let mut w = Self {
            child,
            frames,
            sequence: 0,
        };
        w.send(HostFrame::Hello {
            ipc_major: IPC_MAJOR,
            task_protocol: TASK_PROTOCOL,
            bridge_protocol: BRIDGE_PROTOCOL,
            stream_protocol: STREAM_PROTOCOL,
            reload_protocol: RELOAD_PROTOCOL,
            task_progress_protocol: TASK_PROGRESS_PROTOCOL,
            task_cancel_protocol: TASK_CANCEL_PROTOCOL,
        })
        .await?;
        let ready = w.recv().await?;
        ensure!(
            matches!(&ready,WorkerFrame::Ready{plugin_id,version,..} if plugin_id==id && version==expected),
            "插件版本或就绪状态错误：{ready:?}"
        );
        Ok(w)
    }
    async fn send(&mut self, frame: HostFrame) -> Result<()> {
        write_frame(self.child.stdin.as_mut().unwrap(), &frame).await?;
        Ok(())
    }
    async fn recv(&mut self) -> Result<WorkerFrame> {
        timeout(Duration::from_secs(60), self.frames.recv())
            .await?
            .context("Worker 意外退出")
    }
    async fn call(&mut self, action: &str, params: &Value, task: Option<Uuid>) -> Result<()> {
        self.sequence += 1;
        self.send(HostFrame::Call {
            sequence: self.sequence,
            request_id: Uuid::new_v4().to_string(),
            action: action.into(),
            input: params.as_object().unwrap().clone(),
            task_id: task.map(|k| k.to_string()),
            task_generation: (action == "deployment.run").then_some(1),
        })
        .await
    }
    async fn instance(&mut self, action: &str, params: Value) -> Result<Value> {
        self.call(
            action,
            &params,
            (action != "instance.save").then(Uuid::new_v4),
        )
        .await?;
        loop {
            match self.recv().await? {
                WorkerFrame::Result {
                    sequence, output, ..
                } if sequence == self.sequence => return Ok(Value::Object(output)),
                WorkerFrame::TaskProgress { .. }
                | WorkerFrame::BridgePacket {
                    packet: BridgePacket::Close { .. },
                    ..
                } => (),
                other => bail!("{action} 未通过：{other:?}"),
            }
        }
    }
    async fn shutdown(mut self) -> Result<()> {
        self.send(HostFrame::Shutdown).await?;
        ensure!(
            timeout(Duration::from_secs(10), self.child.wait())
                .await??
                .success(),
            "Worker 退出失败"
        );
        Ok(())
    }
}

struct Fixture {
    steam: Worker,
    docker: Worker,
    state: PathBuf,
    stages: Vec<Value>,
}

impl Fixture {
    async fn invoke(&mut self, action: &str, input: Value, task: Option<Uuid>) -> Result<Value> {
        self.stages.clear();
        self.steam.call(action, &input, task).await?;
        let mut native = None;
        loop {
            let frame = tokio::select! {
                f=self.steam.recv()=>f?,
                f=self.docker.recv()=>{
                    let f=f?;
                    let WorkerFrame::BridgePacket{stream_id,packet,..}=f else {bail!("意外 Docker 回执：{f:?}")};
                    if let BridgePacket::Close{error:Some(ref error)}=packet {println!("Docker 桥接中止：{error:?}");}
                    self.steam.send(HostFrame::BridgePacket{stream_id,side:BridgeSide::Consumer,packet}).await?;
                    continue;
                }
            };
            match frame {
                WorkerFrame::BridgeOpen {
                    provider_id,
                    operation,
                    stream_id,
                    params,
                    ..
                } if provider_id == "process.native" && operation == "check" => {
                    ensure!(!params.contains_key("directoryLayout"));
                    native = Some(stream_id);
                    for packet in [
                        BridgePacket::Event {
                            value: json!({"safe":true}).as_object().unwrap().clone(),
                        },
                        BridgePacket::Close { error: None },
                    ] {
                        self.steam
                            .send(HostFrame::BridgePacket {
                                stream_id,
                                side: BridgeSide::Consumer,
                                packet,
                            })
                            .await?;
                    }
                }
                WorkerFrame::BridgeOpen {
                    provider_id,
                    operation,
                    stream_id,
                    params,
                    ..
                } if provider_id == "process.docker" => {
                    if operation == "run" {
                        ensure!(
                            action == "deployment.run" && params["taskId"] == json!(task),
                            "查证触发重放或串号"
                        );
                        self.stages.push(params["stage"].clone());
                    }
                    self.docker
                        .send(HostFrame::BridgeIncoming {
                            stream_id,
                            operation,
                            params,
                        })
                        .await?;
                }
                WorkerFrame::BridgePacket {
                    stream_id, packet, ..
                } => {
                    if Some(stream_id) != native {
                        self.docker
                            .send(HostFrame::BridgePacket {
                                stream_id,
                                side: BridgeSide::Provider,
                                packet,
                            })
                            .await?;
                    }
                }
                WorkerFrame::TaskRequest {
                    sequence,
                    request: TaskRequest::Get { task_id },
                } if action == "operation.reconcile" => {
                    ensure!(task_id == input["taskId"]);
                    self.steam
                        .send(HostFrame::TaskReply {
                            sequence,
                            result: Ok(TaskSnapshot {
                                task_id: task_id.clone(),
                                plugin_id: "steam.deployment".into(),
                                action: "deployment.run".into(),
                                request_id: task_id,
                                state: TaskState::OutcomeUnknown,
                                created_at_ms: 1,
                                updated_at_ms: 1,
                                plugin_version: env!("CARGO_PKG_VERSION").into(),
                                generation: Some(1),
                                output: None,
                                error: None,
                                cancellation_requested: None,
                            }),
                        })
                        .await?;
                }
                WorkerFrame::TaskProgress { .. } => (),
                WorkerFrame::Result {
                    sequence, output, ..
                } if sequence == self.steam.sequence => return Ok(Value::Object(output)),
                WorkerFrame::Error {
                    sequence,
                    code,
                    message,
                    ..
                } if sequence == self.steam.sequence => {
                    return Ok(json!({"error":code,"message":message}));
                }
                _ => bail!("意外 Steam 回执：{frame:?}"),
            }
        }
    }

    fn idle(&self) -> Result<()> {
        ensure!(
            gsm_steam_maintenance::Store::new(&self.state)
                .lock()?
                .is_empty(),
            "仍有目录占用"
        );
        ensure!(
            fs::read_dir(self.state.join("steam-deployment-data/transient"))?
                .next()
                .is_none(),
            "仍有匿名缓存"
        );
        Ok(())
    }

    async fn deploy(&mut self, game: &Value, task: Uuid) -> Result<Value> {
        let out = self
            .invoke(
                "deployment.run",
                json!({"environment":{},"game":game,"login":{"mode":"anonymous"}}),
                Some(task),
            )
            .await?;
        println!("部署 {task}，阶段 {:?}，回执 {out}", self.stages);
        for stage in &self.stages {
            if stage["stage"] == "download" {
                ensure!(stage.get("directoryLayout") == game.get("directoryLayout"));
            }
        }
        if out.get("error").is_none() {
            ensure!(
                out["completed"] == true
                    && out["directory"] == game["directory"]
                    && out.get("directoryLayout") == game.get("directoryLayout")
            );
            self.idle()?;
        }
        Ok(out)
    }

    async fn failed_start(&mut self, game: Value) -> Result<()> {
        let task = Uuid::new_v4();
        let result = self.deploy(&game, task).await?;
        ensure!(result["error"] == json!(CallCode::OutcomeUnknown) && self.stages.len() == 1);
        ensure!(
            gsm_steam_maintenance::Store::new(&self.state)
                .lock()?
                .get(task)
                .is_some()
        );
        for first in [true, false] {
            let r = self
                .invoke(
                    "operation.reconcile",
                    json!({"taskId":task}),
                    Some(Uuid::new_v4()),
                )
                .await?;
            println!("原号核对 {r}");
            ensure!(
                r["originalTaskId"] == json!(task)
                    && r["leaseReleased"] == first
                    && r["helperCleaned"] == true
                    && r["originalOutcome"] == "outcomeUnknown"
            );
            self.idle()?;
        }
        let entries = fs::read_dir(self.state.join("steam-docker-helpers"))?
            .collect::<std::io::Result<Vec<_>>>()?;
        let mut count = 0;
        for entry in entries {
            if !entry.path().extension().is_some_and(|ext| ext == "json") {
                continue;
            }
            let journal: Value = serde_json::from_slice(&fs::read(entry.path())?)?;
            ensure!(
                journal["taskId"] == json!(task)
                    && journal["container"].as_str().is_some_and(|v| v.len() == 64)
                    && journal["phase"] == "cleaned"
                    && journal["startedAt"].is_null()
            );
            println!("未启动的原容器 {} 已回收", journal["container"]);
            count += 1;
        }
        ensure!(count == 1);
        Ok(())
    }

    async fn layout(&mut self, mut game: Value) -> Result<()> {
        let direct = game.get("directoryLayout").is_some();
        let name = if direct { "root" } else { "legacy" };
        let dir = PathBuf::from(game["directory"].as_str().unwrap());
        ensure!(self.deploy(&game, Uuid::new_v4()).await?["completed"] == true);
        ensure!(
            self.stages.len() == 2
                && self.stages[0]["validate"] == false
                && self.stages[1]["validate"] == true
        );
        let data = if direct {
            dir.clone()
        } else {
            dir.join("server")
        };
        ensure!(
            data.join("steamapps/appmanifest_896660.acf").is_file()
                && direct != dir.join("server").exists()
        );
        let target = if direct { "/data/server" } else { "/data" };
        let id = Uuid::new_v4();
        let cfg = json!({"mode":"docker","image":"docker.io/xiaozhu674/game_container:steam-games-latest","workingDir":"/data/server","args":[LAUNCHER,"/bin/sh","-c",GAME,"qa",name],"mounts":[{"source":dir,"target":target}]});
        self.docker
            .instance(
                "instance.save",
                json!({"name":name,"createId":id,"config":cfg}),
            )
            .await?;
        let start = self
            .docker
            .instance("instance.start", json!({"instanceId":id}))
            .await?;
        let run = &start["run"];
        println!("游戏容器 {name}：{run}");
        ensure!(run["runId"].is_string());
        timeout(Duration::from_secs(12), async {
            while !data.join("qa-started").exists() {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        })
        .await?;
        let stopped = self
            .docker
            .instance(
                "instance.stop",
                json!({"instanceId":id,"runId":run["runId"],"stopInput":"stop\r"}),
            )
            .await?;
        let marker = fs::read_to_string(data.join("qa-started"))?;
        let meta = fs::metadata(&data)?;
        ensure!(
            marker.trim()
                == format!(
                    "{}:{}:{}:{}",
                    meta.dev(),
                    meta.ino(),
                    meta.uid(),
                    meta.gid()
                )
        );
        ensure!(
            stopped["stopMode"] == "exited"
                && fs::read_to_string(data.join("qa-stopped"))? == "stop\n"
        );
        println!(
            "{name} 容器实际目录与宿主一致：{}，命令停机成功",
            marker.trim()
        );
        game["instanceId"] = json!(id);
        game["revision"] = json!("1");
        game["action"] = json!("reinstall");
        game["confirmReinstall"] = json!(true);
        let mut wrong = game.clone();
        if direct {
            wrong.as_object_mut().unwrap().remove("directoryLayout");
        } else {
            wrong["directoryLayout"] = json!("root");
        }
        let manifest = data.join("steamapps/appmanifest_896660.acf");
        let original = fs::read(&manifest)?;
        let unchanged = || -> Result<bool> {
            Ok(fs::read(&manifest)? == original
                && fs::read_to_string(data.join("qa-started"))? == marker
                && fs::read_to_string(data.join("qa-stopped"))? == "stop\n")
        };
        ensure!(
            self.deploy(&wrong, Uuid::new_v4()).await?["error"].is_string()
                && self.stages.is_empty()
                && unchanged()?
        );
        self.idle()?;
        let protected = self.deploy(&game, Uuid::new_v4()).await?;
        ensure!(
            protected["error"] == "unavailable"
                && protected["message"]
                    .as_str()
                    .is_some_and(|msg| msg.contains("links and child mounts are not accessible"))
                && self.stages == [json!({"stage":"probe"})]
                && unchanged()?
        );
        // 仅在本次全新夹具内核对并移除镜像启动器创建的两条链接，不跟随链接，不改生产清理规则。
        let links = [32, 64].map(|arch| {
            (
                data.join(format!(".gsm-game-home/.steam/sdk{arch}/steamclient.so")),
                PathBuf::from(format!("/opt/steamcmd/linux{arch}/steamclient.so")),
            )
        });
        for (link, target) in &links {
            let parent = link.parent().unwrap();
            ensure!(parent.canonicalize()? == parent && parent.starts_with(&data));
            ensure!(fs::read_link(link)? == *target);
        }
        for (link, target) in links {
            ensure!(fs::read_link(&link)? == target);
            fs::remove_file(link)?;
        }
        println!("{name} 错布局及含链接重装均未写入；已核对并移除两条夹具 SDK 链接");
        self.idle()?;
        ensure!(
            self.deploy(&game, Uuid::new_v4()).await?["completed"] == true
                && !data.join("qa-stopped").exists()
                && manifest.is_file()
        );
        ensure!(direct != dir.join("server").exists());
        self.docker
            .instance("instance.delete", json!({"instanceId":id}))
            .await?;
        Ok(())
    }
}

#[tokio::test]
#[ignore = "只在隔离 Engine 上使用离线替身镜像和本轮签名包"]
async fn steam_layout_engine() -> Result<()> {
    let base = fs::canonicalize(env::var("GSM_STEAM_QA_ROOT")?)?;
    ensure!(fs::read_dir(&base)?.next().is_none(), "需要全新空目录");
    let socket = env::var("GSM_STEAM_QA_SOCKET")?;
    ensure!(Path::new(&socket).is_absolute());
    let state = base.join("state");
    fs::create_dir(&state)?;
    fs::set_permissions(&state, fs::Permissions::from_mode(0o700))?;
    let meta = fs::metadata(&state)?;
    ensure!(
        meta.uid() != 0 && meta.gid() != 0,
        "请用隔离的非 root 身份测试"
    );
    let node = Uuid::new_v4();
    println!("隔离节点 {node}，Worker {}:{}", meta.uid(), meta.gid());
    for (name, v) in [
        ("node-identity.json", json!({"nodeId":node})),
        ("process.docker.json", json!({"socketPath":socket})),
    ] {
        fs::write(state.join(name), v.to_string())?;
        fs::set_permissions(state.join(name), fs::Permissions::from_mode(0o600))?;
    }
    let manifest: serde_json::Value =
        serde_json::from_str(include_str!("../../build-manifest.json"))?;
    let docker_version = manifest["plugins"]
        .as_array()
        .and_then(|list| list.iter().find(|p| p["id"] == "process.docker"))
        .and_then(|p| p["version"].as_str())
        .ok_or_else(|| anyhow::anyhow!("构建清单缺少 Docker 插件版本"))?;
    let mut f = Fixture {
        steam: Worker::start(
            &state,
            "GSM_STEAM_QA_PLUGIN",
            "steam.deployment",
            env!("CARGO_PKG_VERSION"),
        )
        .await?,
        docker: Worker::start(
            &state,
            "GSM_STEAM_QA_DOCKER",
            "process.docker",
            docker_version,
        )
        .await?,
        state,
        stages: vec![],
    };
    let ready = f.invoke("environment.get", json!({}), None).await?;
    println!("环境检查 {ready}");
    ensure!(
        ready["rootLayout"] == true
            && ready["ready"] == true
            && ready["imageId"] == env::var("GSM_STEAM_QA_IMAGE_ID")?,
        "离线夹具镜像不匹配"
    );
    let direct = json!({"action":"install","directory":base.join("root"),"appId":"896660","directoryLayout":"root"});
    if env::var("GSM_STEAM_QA_FAIL_START").as_deref() == Ok("1") {
        f.failed_start(direct).await?;
    } else {
        f.layout(direct.clone()).await?;
        f.layout(json!({"action":"install","directory":base.join("legacy"),"appId":"896660"}))
            .await?;
        let dir = fs::canonicalize(env::var("GSM_STEAM_QA_DENIED")?)?;
        let md = fs::metadata(&dir)?;
        ensure!(
            md.uid() == 0
                && md.gid() == 0
                && md.mode() & 0o777 == 0o755
                && fs::read_dir(&dir)?.next().is_none()
        );
        let mut game = direct;
        game["directory"] = json!(dir);
        ensure!(
            f.deploy(&game, Uuid::new_v4()).await?["error"].is_string()
                && fs::read_dir(&dir)?.next().is_none()
        );
        f.idle()?;
    }
    f.steam.shutdown().await?;
    f.docker.shutdown().await?;
    Ok(())
}
