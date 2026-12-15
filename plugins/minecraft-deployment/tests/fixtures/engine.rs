//! 只模拟宿主调度、原部署凭据、非 Docker 提供方和下载字节。两个业务 Worker 均来自离线包。
use super::*;
use anyhow::{Context, Result, bail, ensure};
use std::{
    env,
    os::unix::fs::{MetadataExt, PermissionsExt, chown},
    path::{Path, PathBuf},
};
use tokio::process::{Child, ChildStdout};

const IMAGE: &str = "docker.io/xiaozhu674/game_container:minecraft-java-latest";
struct Engine {
    socket: String,
    uid: u32,
    gid: u32,
    node: Uuid,
    container: String,
}

impl Engine {
    fn command(&self, args: &[&str]) -> Result<String> {
        let result = std::process::Command::new("docker")
            .env_remove("DOCKER_CONTEXT")
            .env_remove("DOCKER_HOST")
            .args(["--host", &format!("unix://{}", self.socket)])
            .args(args)
            .output()?;
        ensure!(
            result.status.success(),
            "独立 Engine 失败：{}",
            String::from_utf8_lossy(&result.stderr)
        );
        Ok(String::from_utf8(result.stdout)?.trim().to_owned())
    }
    fn helpers(&self) -> Result<String> {
        self.command(&[
            "ps",
            "-aq",
            "--no-trunc",
            "--filter",
            &format!("label=io.gsm.minecraft.node={}", self.node),
        ])
    }
    fn private(&self, path: &Path, contents: Option<Value>) -> Result<()> {
        let mode = if let Some(value) = contents {
            fs::write(path, value.to_string())?;
            0o600
        } else {
            fs::create_dir(path)?;
            0o700
        };
        fs::set_permissions(path, fs::Permissions::from_mode(mode))?;
        chown(path, Some(self.uid), Some(self.gid))?;
        Ok(())
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        // 异常时也只回收本次随机节点的未运行容器，不强制停止或按名称误删。
        let mut ids = self.helpers().unwrap_or_default();
        if !self.container.is_empty() {
            ids.push('\n');
            ids.push_str(&self.container);
        }
        for id in ids
            .lines()
            .filter(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()))
        {
            if let Err(e) = self.command(&["rm", id]) {
                eprintln!("待人工核对测试容器 {id}：{e}");
            }
        }
    }
}

struct Worker {
    child: Child,
    input: ChildStdin,
    output: ChildStdout,
}
impl Worker {
    async fn start(
        e: &Engine,
        state: &Path,
        pkg: &Path,
        plugin: &str,
        version: &str,
    ) -> Result<Self> {
        let exe = pkg
            .join("plugins")
            .join(plugin)
            .join(format!("gsm-plugin-{}", plugin.replace('.', "-")));
        let mut child = Command::new(&exe)
            .env_clear()
            .env("GSM_NODE_STATE_DIRECTORY", state)
            .env(
                "GSM_PLUGIN_CONFIG_PATH",
                state.join(format!("{plugin}.json")),
            )
            .current_dir(state)
            .gid(e.gid)
            .uid(e.uid)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .with_context(|| format!("启动 {}", exe.display()))?;
        let mut w = Self {
            input: child.stdin.take().unwrap(),
            output: child.stdout.take().unwrap(),
            child,
        };
        w.send(HostFrame::Hello {
            ipc_major: IPC_MAJOR,
            task_protocol: TASK_PROTOCOL,
            stream_protocol: STREAM_PROTOCOL,
            reload_protocol: RELOAD_PROTOCOL,
            bridge_protocol: BRIDGE_PROTOCOL,
            task_progress_protocol: TASK_PROGRESS_PROTOCOL,
            task_cancel_protocol: TASK_CANCEL_PROTOCOL,
        })
        .await?;
        let hello = w.recv().await?;
        ensure!(
            matches!(&hello,WorkerFrame::Ready{plugin_id,version:v,..} if plugin_id==plugin && v==version),
            "正式插件版本或就绪状态不符：{hello:?}"
        );
        Ok(w)
    }
    async fn send(&mut self, frame: HostFrame) -> Result<()> {
        write_frame(&mut self.input, &frame).await?;
        Ok(())
    }
    async fn recv(&mut self) -> Result<WorkerFrame> {
        timeout(Duration::from_secs(90), read_frame(&mut self.output))
            .await??
            .context("Worker 已退出")
    }
}

struct Test {
    state: PathBuf,
    game: PathBuf,
    record: Value,
    target: Value,
    bytes: Vec<u8>,
    sha: String,
    install: Uuid,
    sequence: u64,
    downloads: usize,
    dispatches: usize,
}

impl Test {
    async fn call(
        &mut self,
        mc: &mut Worker,
        docker: &mut Worker,
        action: &str,
        params: Value,
        case: &str,
    ) -> Result<Value> {
        self.sequence += 1;
        let seq = self.sequence;
        let task = if action == "mods.install" {
            self.install
        } else {
            Uuid::new_v4()
        };
        mc.send(HostFrame::Call {
            sequence: seq,
            request_id: if action == "mods.install" {
                self.install.to_string()
            } else {
                task.to_string()
            },
            action: action.into(),
            input: object(params),
            task_id: (action != "mods.prepare").then(|| task.to_string()),
            task_generation: (action == "mods.install").then_some(1),
        })
        .await?;
        loop {
            match mc.recv().await? {
                WorkerFrame::TaskRequest {
                    sequence,
                    request: TaskRequest::Get { task_id },
                } => {
                    let deploy = self.record["taskId"] == task_id;
                    ensure!(deploy || task_id == self.install.to_string(), "任务串号");
                    let mut receipt = self.record.clone();
                    receipt["instanceTemplate"] = self.record["template"].clone();
                    mc.send(HostFrame::TaskReply {
                        sequence,
                        result: Ok(TaskSnapshot {
                            task_id: task_id.clone(),
                            plugin_id: "minecraft.deployment".into(),
                            action: if deploy {
                                "deployment.run"
                            } else {
                                "mods.install"
                            }
                            .into(),
                            request_id: task_id,
                            state: if deploy {
                                TaskState::Succeeded
                            } else {
                                TaskState::OutcomeUnknown
                            },
                            created_at_ms: 1,
                            updated_at_ms: 1,
                            plugin_version: "0.2.1".into(),
                            generation: Some(1),
                            output: deploy.then(|| object(receipt)),
                            error: None,
                            cancellation_requested: None,
                        }),
                    })
                    .await?;
                }
                WorkerFrame::BridgeOpen {
                    stream_id,
                    provider_id,
                    operation,
                    params,
                    ..
                } => {
                    match provider_id.as_str() {
                        "process.native" if operation == "check" => {
                            packet(&mut mc.input, stream_id, event(json!({"safe":true}))).await
                        }
                        "network.egress" if operation == "download" => {
                            self.downloads += 1;
                            packet(&mut mc.input,stream_id,event(json!({"type":"headers","protocol":"HTTP/2","status":200,"headers":[],"contentLength":self.bytes.len()}))).await;
                            packet(
                                &mut mc.input,
                                stream_id,
                                BridgePacket::data(self.bytes.clone())?,
                            )
                            .await;
                            packet(&mut mc.input,stream_id,event(json!({"type":"transferComplete","phase":"downloading","bytesTransferred":self.bytes.len()}))).await;
                            packet(&mut mc.input, stream_id, BridgePacket::Eof).await;
                        }
                        "process.docker" => {
                            if operation == "check" {
                                println!("{case} 维护核验参数：{params:?}");
                            }
                            if operation == "minecraftRun"
                                && !params.contains_key("recoverPublication")
                            {
                                self.dispatches += 1;
                                ensure!(
                                    params["taskId"] == self.install.to_string()
                                        && params["stage"]["kind"] == "publishMod",
                                    "不是已认领的原发布"
                                );
                                if case == "collision" {
                                    fs::write(self.game.join("mods/sample.jar"), b"original")?;
                                }
                                if case == "replace" {
                                    fs::rename(self.game.join("mods"), self.game.join("held"))?;
                                    fs::create_dir(self.game.join("mods"))?;
                                }
                            }
                            docker
                                .send(HostFrame::BridgeIncoming {
                                    stream_id,
                                    operation: operation.clone(),
                                    params,
                                })
                                .await?;
                            loop {
                                let frame = docker.recv().await?;
                                let WorkerFrame::BridgePacket {
                                    stream_id: id,
                                    packet: payload,
                                    ..
                                } = frame
                                else {
                                    bail!("意外 Docker 帧 {frame:?}")
                                };
                                ensure!(id == stream_id, "Docker 桥接回执串号");
                                let closed = matches!(payload, BridgePacket::Close { .. });
                                println!("{case} {provider_id} {operation} #{id}：{payload:?}");
                                packet(&mut mc.input, stream_id, payload).await;
                                if closed {
                                    break;
                                }
                            }
                            continue;
                        }
                        _ => bail!("意外调用 {provider_id}:{operation}"),
                    }
                    packet(
                        &mut mc.input,
                        stream_id,
                        BridgePacket::Close { error: None },
                    )
                    .await;
                }
                WorkerFrame::TaskProgress { .. } | WorkerFrame::BridgePacket { .. } => (),
                WorkerFrame::Result {
                    sequence, output, ..
                } if sequence == seq => return Ok(Value::Object(output)),
                WorkerFrame::Error {
                    sequence,
                    code,
                    message,
                    ..
                } if sequence == seq && action == "mods.install" => {
                    println!("{case} 安装回执：{message}");
                    return Ok(json!({"error":code}));
                }
                frame => bail!("{action} 意外回执 {frame:?}"),
            }
        }
    }

    async fn install(&mut self, mc: &mut Worker, docker: &mut Worker, case: &str) -> Result<Value> {
        self.install = Uuid::new_v4();
        let list = self
            .call(mc, docker, "mods.list", json!({"target":self.target}), case)
            .await?;
        let ticket=self.call(mc,docker,"mods.prepare",json!({"target":self.target,"snapshot":list["snapshot"],"requestId":self.install,"url":"https://fixture.invalid/sample.jar","file":{"source":"modrinth","projectId":"project","versionId":"version","fileId":"file","name":"sample.jar","size":self.bytes.len(),"algorithm":"sha256","digest":self.sha,"minecraftVersion":"1.21.1","loader":"fabric","serverSide":true,"required":[],"conflicts":[]}}),case).await?;
        let output = self
            .call(
                mc,
                docker,
                "mods.install",
                json!({"ticketId":ticket["ticketId"]}),
                case,
            )
            .await?;
        println!("{case} 安装 {}：{output}", self.install);
        Ok(output)
    }

    async fn reconcile(
        &mut self,
        mc: &mut Worker,
        docker: &mut Worker,
        case: &str,
    ) -> Result<Value> {
        let prior = (self.downloads, self.dispatches);
        let out = self
            .call(
                mc,
                docker,
                "mods.reconcile",
                json!({"taskId":self.install,"requestId":self.install}),
                case,
            )
            .await?;
        ensure!(
            prior == (self.downloads, self.dispatches) && out["taskId"] == json!(self.install),
            "查证重放或串号"
        );
        ensure!(
            gsm_steam_maintenance::Store::new(&self.state)
                .lock()?
                .is_empty()
                && !self
                    .state
                    .join("minecraft-deployment-data/staging")
                    .join(self.install.to_string())
                    .exists(),
            "租约或暂存残留"
        );
        println!("{case} 原号查证：{out}");
        Ok(out)
    }
}

fn load(path: impl AsRef<Path>) -> Result<Value> {
    Ok(serde_json::from_slice(&fs::read(path)?)?)
}

pub(super) async fn run() -> Result<()> {
    let root = fs::canonicalize(env::var("MC_ROOT")?)?;
    let old = PathBuf::from(env::var("MC_OLD")?);
    let new = PathBuf::from(env::var("MC_NEW")?);
    let socket = env::var("MC_SOCKET")?;
    let uid = env::var("MC_UID")?.parse::<u32>()?;
    let gid = env::var("MC_GID")?.parse::<u32>()?;
    ensure!(
        uid != 0
            && gid != 0
            && unsafe { libc::geteuid() } == 0
            && Path::new(&socket).is_absolute()
            && old.is_absolute()
            && new.is_absolute(),
        "必须提供临时非特权身份和隔离路径"
    );
    let temp = tempfile::Builder::new()
        .prefix("mod-bind-")
        .tempdir_in(&root)?;
    let base = temp.path();
    let state = base.join("state");
    let game = base.join("game");
    let mods = game.join("mods");
    let dest = mods.join("sample.jar");
    fs::create_dir_all(&mods)?;
    for path in [base, &game, &mods] {
        fs::set_permissions(path, fs::Permissions::from_mode(0o755))?;
    }
    fs::write(game.join("server.jar"), b"server")?;
    fs::set_permissions(game.join("server.jar"), fs::Permissions::from_mode(0o644))?;
    let mut e = Engine {
        socket,
        uid,
        gid,
        node: Uuid::new_v4(),
        container: String::new(),
    };
    let engine = e.command(&["info", "--format", "{{.ID}}"])?;
    let image = e.command(&["image", "inspect", "--format", "{{.Id}}", IMAGE])?;
    println!(
        "隔离节点 {}，目录 {}，Worker {uid}:{gid}，Engine {engine}，镜像 {image}",
        e.node,
        base.display()
    );
    let nonce = Uuid::new_v4();
    let instance = Uuid::new_v4();
    let deployment = Uuid::new_v4();
    let config = json!({"mode":"docker","image":IMAGE,"args":["java21","-jar","server.jar"],"workingDir":"/data","mounts":[{"source":game,"target":"/data","readOnly":false}]});
    let hash = hex::encode(Sha256::digest(config.to_string()));
    // CLI -it 会强制 StdinOnce=true，故与正式 Worker 一样使用明确的创建参数。
    let body = json!({"Image":image,"Entrypoint":["/usr/bin/false"],"Cmd":config["args"],"WorkingDir":"/data",
        "Tty":true,"OpenStdin":true,"StdinOnce":false,
        "Labels":{"io.gsm.node":e.node,"io.gsm.provider":"process.docker","io.gsm.instance":instance,"io.gsm.create":nonce,"io.gsm.config":hash},
        "HostConfig":{"NetworkMode":"none","AutoRemove":false,"CapDrop":["ALL"],"SecurityOpt":["no-new-privileges"],
        "Mounts":[{"Type":"bind","Source":game,"Target":"/data","ReadOnly":false,"BindOptions":{"NonRecursive":true,"Propagation":"rprivate"}}]}});
    let result = std::process::Command::new("/usr/bin/curl")
        .env_clear()
        .args([
            "-q",
            "-sS",
            "--noproxy",
            "*",
            "--unix-socket",
            &e.socket,
            "--max-time",
            "60",
            "-H",
            "Content-Type: application/json",
            "--data-binary",
            &body.to_string(),
            "http://localhost/v1.44/containers/create",
        ])
        .output()?;
    ensure!(
        result.status.success(),
        "创建夹具请求失败：{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let response: Value = serde_json::from_slice(&result.stdout)?;
    e.container = response["Id"]
        .as_str()
        .filter(|id| id.len() == 64 && id.bytes().all(|b| b.is_ascii_hexdigit()))
        .with_context(|| format!("创建夹具未返回完整容器 ID：{response}"))?
        .into();
    println!("仅创建不启动的模拟容器 {}", e.container);
    println!("模拟容器核验字段：{}",e.command(&["inspect","--format","{{.Config.Tty}} {{.Config.OpenStdin}} {{.Config.StdinOnce}} {{.HostConfig.AutoRemove}} {{.State.Status}} {{json .Mounts}} {{json .Config.Labels}}", &e.container])?);
    let process = state.join("process-docker-data");
    let data = state.join("minecraft-deployment-data");
    let records = data.join("deployments");
    for path in [&state, &process, &data, &records] {
        e.private(path, None)?;
    }
    e.private(
        &state.join("node-identity.json"),
        Some(json!({"nodeId":e.node})),
    )?;
    e.private(
        &state.join("process.docker.json"),
        Some(json!({"socketPath":e.socket})),
    )?;
    e.private(&process.join("state.json"),Some(json!({"version":1,"retiring":false,"operations":{},"engine":{"id":engine,"socket_path":e.socket},"instances":{instance.to_string():{"instance":{"instanceId":instance,"name":"fixture","revision":1,"state":"stopped","config":config},"binding":{"nonce":nonce,"digest":hash,"containerId":e.container},"history":{}}}})))?;
    let record = json!({"taskId":deployment,"directory":game,"core":"fabric","minecraftVersion":"1.21.1","build":"0.16.1","javaMajor":21,"javaProgram":"java","status":"deployed","eula":"accepted","serverProperties":"written","updatedAtMs":1,"runtime":{"kind":"image","engineId":engine,"expectedImageId":image},"artifact":{"file":"server.jar","size":6,"sha256":hex::encode(Sha256::digest(b"server"))},"template":{"input":{"config":config}}});
    let key = hex::encode(Sha256::digest(game.to_str().unwrap()));
    e.private(&records.join(format!("{key}.json")), Some(record.clone()))?;
    let target = json!({"instanceId":instance,"deploymentTaskId":deployment,"mode":"docker","revision":"1","directory":game,"core":"fabric","minecraftVersion":"1.21.1","build":"0.16.1"});
    let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
    zip.start_file("fabric.mod.json", zip::write::SimpleFileOptions::default())?;
    zip.write_all(br#"{"id":"fixture"}"#)?;
    let bytes = zip.finish()?.into_inner();
    let mut t = Test {
        state: state.clone(),
        game: game.clone(),
        target,
        record,
        sha: hex::encode(Sha256::digest(&bytes)),
        bytes,
        install: Uuid::nil(),
        sequence: 0,
        downloads: 0,
        dispatches: 0,
    };
    let mut mc = Worker::start(&e, &state, &old, "minecraft.deployment", "0.2.1").await?;
    let mut docker = Worker::start(&e, &state, &old, "process.docker", "0.2.15").await?;
    ensure!(
        t.install(&mut mc, &mut docker, "old").await?["error"] == "outcome_unknown",
        "旧挂载未按预期失败"
    );
    let receipt = load(
        data.join("staging")
            .join(t.install.to_string())
            .join("publication.json"),
    )?;
    let helper = state.join("minecraft-docker-helpers").join(format!(
        "{}.json",
        receipt["nonce"].as_str().context("无 nonce")?
    ));
    let journal = load(&helper)?;
    let id = journal["container"].as_str().context("无原容器 ID")?;
    let observed: Value =
        serde_json::from_str(&e.command(&["inspect", "--format", "{{json .State}}", id])?)?;
    println!("旧挂载证据 {observed}");
    ensure!(
        receipt["status"] == "prepared"
            && journal["phase"] == "starting"
            && observed["Status"] == "created"
            && observed["Running"] == false
            && observed["StartedAt"] == "0001-01-01T00:00:00Z"
            && observed["Error"]
                .as_str()
                .is_some_and(|s| s.contains("/proc/") && s.contains("invalid argument"))
            && !dest.exists(),
        "未复现原挂载错误"
    );
    mc.child.kill().await?;
    docker.child.kill().await?;
    let mut mc = Worker::start(&e, &state, &new, "minecraft.deployment", "0.2.2").await?;
    let mut docker = Worker::start(&e, &state, &new, "process.docker", "0.2.16").await?;
    ensure!(
        t.reconcile(&mut mc, &mut docker, "old").await?["status"] == "notPublished"
            && load(&helper)?["phase"] == "cleaned"
            && e.helpers()?.is_empty()
            && !dest.exists(),
        "未完成原号清理"
    );
    for case in ["replace", "collision", "publish"] {
        let out = t.install(&mut mc, &mut docker, case).await?;
        ensure!(e.helpers()?.is_empty(), "发布后仍有测试 helper");
        if case == "replace" {
            ensure!(
                out["error"] == "unavailable"
                    && !dest.exists()
                    && !game.join("held/sample.jar").exists(),
                "替换目录未拒绝"
            );
            fs::remove_dir(&mods)?;
            fs::rename(game.join("held"), &mods)?;
        } else if case == "collision" {
            ensure!(
                out["error"] == "unavailable"
                    && fs::read(&dest)? == b"original"
                    && t.reconcile(&mut mc, &mut docker, case).await?["status"] == "notPublished",
                "同名未保留"
            );
            fs::remove_file(&dest)?;
        } else {
            ensure!(
                out["status"] == "installed"
                    && out["installed"]["sha256"] == t.sha
                    && fs::read(&dest)? == t.bytes
                    && fs::metadata(&dest)?.uid() == 0
                    && t.reconcile(&mut mc, &mut docker, case).await?["status"] == "installed",
                "未通过原号成品核验"
            );
        }
    }
    let m = fs::metadata(&mods)?;
    ensure!(
        m.uid() == 0
            && m.gid() == 0
            && m.mode() & 0o7777 == 0o755
            && (t.downloads, t.dispatches) == (4, 4),
        "属主、权限或调用次数异常"
    );
    mc.child.kill().await?;
    docker.child.kill().await?;
    ensure!(
        e.command(&["inspect", "--format", "{{.State.Status}}", &e.container])? == "created",
        "模拟实例不应启动"
    );
    e.command(&["rm", &e.container])?;
    e.container.clear();
    temp.close()?;
    println!(
        "原号清理、替换拒绝、同名不覆盖、root:root 0755 受管发布及摘要查证通过，测试对象已清理"
    );
    Ok(())
}
