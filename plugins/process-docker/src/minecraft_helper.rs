//! 项目镜像内的 Java 探测、固定安装器和隔离模组发布；容器归属与清理复用 Steam 台账。
use super::*;
use crate::{
    engine::MinecraftImage,
    image,
    model::{Fault, State},
    reconcile::{get, stopped},
};
#[path = "mod_writer.rs"]
mod writer;

pub(crate) const CONTRACT: &str = "minecraft.deployment.helper";
pub(crate) const OPS: &[&str] = &["minecraftPreflight", "minecraftRun", "minecraftImage"];
const INSTANCE_IMAGE: &str = "minecraftImage";
pub(crate) const IMAGE: &str = "docker.io/xiaozhu674/game_container:minecraft-java-latest";
pub(crate) const BEDROCK_IMAGE: &str = "docker.io/library/ubuntu:22.04";
pub(crate) const CHANGED: &str =
    "[MC_IMAGE_CHANGED] 目标 Docker Engine 或准确标签的镜像 ID 已变化；请刷新后重新选择";
pub(crate) const UNAVAILABLE: &str = "[MC_IMAGE_UNAVAILABLE] 未核实 Linux amd64 的 Minecraft 运行时镜像，或其标签正在维护；请检查环境后刷新";
pub(super) const NODE: &str = "io.gsm.minecraft.node";
pub(super) const NONCE: &str = "io.gsm.minecraft.helper";
pub(super) const TASK: &str = "io.gsm.minecraft.task";
const ROOT: &str = "minecraft-docker-helpers";
const MAJORS: [u32; 6] = [8, 11, 16, 17, 21, 25];

pub(crate) fn image_lock(service: &Service) -> Result<(File, File), Fault> {
    image::lock(service.store.node_state(), IMAGE).map_err(|_| Fault::unavailable(UNAVAILABLE))
}

pub(crate) async fn verified_image(
    engine: &Engine,
    reference: &str,
    expected: Option<&str>,
) -> Result<String, Fault> {
    let image = engine
        .inspect_tag(reference)
        .await
        .map_err(|cause| match cause {
            crate::engine::EngineError::Connect(ref reason) if reason == CHANGED => {
                Fault::unavailable(CHANGED)
            }
            _ => Fault::unavailable(UNAVAILABLE),
        })?
        .ok_or_else(|| {
            Fault::unavailable(if expected.is_some() {
                CHANGED
            } else {
                UNAVAILABLE
            })
        })?;
    let id = image["id"]
        .as_str()
        .filter(|id| image::digest(id))
        .ok_or_else(|| Fault::unavailable(UNAVAILABLE))?;
    if expected.is_some_and(|expected| id != expected) {
        return Err(Fault::unavailable(CHANGED));
    }
    Ok(id.into())
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Run {
    task_id: Uuid,
    nonce: Uuid,
    engine_id: String,
    expected_image_id: String,
    directory: PathBuf,
    /// 部署记录给出的 Java 主版本。没有部署记录的受管发布使用实例自身的镜像，不固定 Java，省略。
    #[serde(default)]
    java_major: Option<u32>,
    stage: Stage,
    timeout_seconds: u64,
}

/// 没有部署记录的模组发布先查询实例当前容器的镜像；修订号与发布请求一致。
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct InstanceImage {
    pub(crate) instance_id: Uuid,
    pub(crate) revision: String,
}

#[derive(Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
enum Stage {
    Probe,
    PublishMod,
    Fabric {
        minecraft_version: String,
        loader: String,
    },
    Forge,
}

fn version(value: &str) -> bool {
    (1..=32).contains(&value.len())
        && value.starts_with(|c: char| c.is_ascii_digit())
        && value
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'_' | b'+' | b'-'))
}

// Java 与参数均为固定 argv；脚本仅核对本次镜像的真实 Java 主版本，不解释请求内容。
const ENTRY: &str = r#"set -eu
java="$1"; major="$2"; shift 2
actual=$("$java" -version 2>&1) || exit 90
if [ "$major" = 8 ]; then major='1\.8'; fi
printf '%s\n' "$actual" | grep -Eq "^(openjdk|java) version \"${major}([._+\"-])" || exit 91
if [ "$#" != 0 ]; then "$java" "$@" || exit 92; fi"#;

impl Run {
    fn valid(&self) -> bool {
        !self.task_id.is_nil()
            && !self.nonce.is_nil()
            && self.nonce != self.task_id
            && image::valid_engine_id(&self.engine_id)
            && image::digest(&self.expected_image_id)
            // 只有受管发布允许省略 Java 主版本：没有部署记录的实例不固定 Java 与项目镜像。
            && match self.java_major {
                Some(major) => MAJORS.contains(&major),
                None => matches!(self.stage, Stage::PublishMod),
            }
            && (1..=14_400).contains(&self.timeout_seconds)
            && self.directory.is_absolute()
            && match &self.stage {
                Stage::Fabric {
                    minecraft_version,
                    loader,
                } => version(minecraft_version) && version(loader),
                Stage::PublishMod => self.timeout_seconds == 120,
                _ => true,
            }
    }

    fn wire(
        &self,
        node_state: &Path,
        engine_socket: &Path,
        labels: BTreeMap<String, String>,
        uid: u32,
        gid: u32,
    ) -> Result<Value> {
        let probe = matches!(self.stage, Stage::Probe);
        // valid() 已要求安装与探测阶段提供 Java 主版本；受管发布不经过这里。
        let major = self.java_major.expect("安装与探测阶段必须提供 Java 主版本");
        let mut cmd = vec![
            "-c".into(),
            ENTRY.into(),
            "gsm-minecraft".into(),
            format!("/usr/local/bin/java{major}"),
            major.to_string(),
        ];
        let mounts = if probe {
            Vec::new()
        } else {
            let data = Scope::capture(&self.directory)?;
            ensure!(
                data.path() == self.directory && fs::symlink_metadata(data.path())?.is_dir(),
                "Minecraft 部署目录已重定向或不是普通目录"
            );
            let socket = fs::canonicalize(engine_socket)?;
            ensure!(
                !data.path().starts_with(node_state)
                    && !node_state.starts_with(data.path())
                    && !socket.starts_with(data.path()),
                "Minecraft helper 的部署挂载会暴露节点私有状态或 Docker 套接字"
            );
            let installer = node_state
                .join("minecraft-deployment-data/staging")
                .join(self.task_id.to_string())
                .join("installer.jar");
            let meta = fs::symlink_metadata(&installer)?;
            ensure!(
                meta.is_file() && meta.uid() == uid && fs::canonicalize(&installer)? == installer,
                "Minecraft 安装器不是本任务暂存的普通文件"
            );
            cmd.extend(["-jar".into(), "/tmp/gsm-installer.jar".into()]);
            match &self.stage {
                Stage::Fabric {
                    minecraft_version,
                    loader,
                } => cmd.extend([
                    "server".into(),
                    "-dir".into(),
                    "/data".into(),
                    "-mcversion".into(),
                    minecraft_version.clone(),
                    "-loader".into(),
                    loader.clone(),
                    "-downloadMinecraft".into(),
                ]),
                Stage::Forge => cmd.extend(["--installServer".into(), "/data".into()]),
                Stage::Probe | Stage::PublishMod => unreachable!(),
            }
            vec![
                json!({"Type":"bind","Source":data.path(),"Target":"/data","ReadOnly":false,"BindOptions":{"NonRecursive":true}}),
                json!({"Type":"bind","Source":installer,"Target":"/tmp/gsm-installer.jar","ReadOnly":true}),
            ]
        };
        Ok(
            json!({"Image":self.expected_image_id,"Entrypoint":["/bin/sh"],"Cmd":cmd,
            "User":format!("{uid}:{gid}"),"WorkingDir":if probe { "/" } else { "/data" },
            "Env":["HOME=/tmp"],"Tty":true,"OpenStdin":false,"Labels":labels,
            "HostConfig":{"AutoRemove":false,"LogConfig":{"Type":"none"},"Mounts":mounts,
                "NetworkMode":if probe { "none" } else { "bridge" },
                "CapDrop":["ALL"],"SecurityOpt":["no-new-privileges"]}}),
        )
    }
}

pub(crate) async fn bridge(
    service: &Service,
    action: &str,
    input: Object,
    mut stream: BridgeStream,
) -> Result<(), BridgeError> {
    if action == OPS[0] && input.is_empty() {
        let (engine, id) = engine(service)
            .await
            .map_err(|_| BridgeError::new("imageUnavailable", UNAVAILABLE))?;
        let image = verified_image(&engine, IMAGE, None)
            .await
            .map_err(image_error)?;
        return send(&mut stream, &json!({"ready":true,"engineId":id,"expectedImageId":image,"reference":IMAGE,"javaMajors":MAJORS}))
            .await.map_err(|_| BridgeError::new("imageUnavailable", UNAVAILABLE));
    }
    if action == OPS[1]
        && input.len() == 1
        && let Some(value) = input.get("recoverPublication")
    {
        let original: Publication = serde_json::from_value(value.clone())
            .map_err(|_| BridgeError::new("invalidArgument", "原模组任务标识无效"))?;
        recover_publication(service, &original)
            .await
            .map_err(|_| unknown())?;
        return send(
            &mut stream,
            &json!({"taskId":original.task_id,"nonce":original.nonce,"cleaned":true}),
        )
        .await
        .map_err(|_| unknown());
    }
    if action == INSTANCE_IMAGE {
        let unavailable = |message: String| BridgeError::new("imageUnavailable", message);
        let query: InstanceImage = serde_json::from_value(Value::Object(input))
            .map_err(|_| BridgeError::new("invalidArgument", "实例镜像查询参数无效"))?;
        let reply = instance_image(service, &query)
            .await
            .map_err(|e| unavailable(format!("{e:#}")))?;
        return send(&mut stream, &reply)
            .await
            .map_err(|_| unavailable(UNAVAILABLE.into()));
    }
    let mut body = input;
    let claim = body.remove("claim");
    let request = serde_json::from_value::<Run>(Value::Object(body.clone()))
        .ok()
        .filter(|request| action == OPS[1] && request.valid())
        .ok_or_else(|| BridgeError::new("invalidArgument", "Minecraft helper 请求格式无效"))?;
    let valid_claim = claim
        .as_ref()
        .and_then(Value::as_str)
        .and_then(|name| {
            name.strip_prefix("mc-helper-")
                .filter(|suffix| {
                    !suffix.is_empty()
                        && suffix.len() <= 24
                        && suffix.bytes().all(|byte| byte.is_ascii_alphanumeric())
                })
                .map(|_| name)
        })
        .and_then(|name| {
            read_json::<Object>(
                &service
                    .store
                    .node_state()
                    .join("minecraft-deployment-data/staging")
                    .join(request.task_id.to_string())
                    .join(name),
                8192,
            )
            .ok()
            .flatten()
        })
        .is_some_and(|original| original == body);
    if !valid_claim
        || (matches!(request.stage, Stage::PublishMod)
            && claim.as_ref().and_then(Value::as_str) != Some("mc-helper-publish"))
    {
        return Err(BridgeError::new(
            "helperFailed",
            "Minecraft helper 目录及镜像不对应原部署任务",
        ));
    }
    let response = run(service, &request, &mut stream).await?;
    send(&mut stream, &response).await.map_err(|_| unknown())
}

fn image_error(error: Fault) -> BridgeError {
    if error.message == CHANGED {
        BridgeError::new("imageChanged", CHANGED)
    } else {
        BridgeError::new("imageUnavailable", UNAVAILABLE)
    }
}

/// 没有部署记录的模组发布：回报实例当前容器实际使用的完整镜像 ID、Engine 与运行用户，
/// 供随后的受管发布固定预期镜像。容器不存在或未停止时不能确定要使用的镜像；
/// 镜像不适合助手执行（非 amd64、声明额外 VOLUME）或运行用户无法核实成 `uid:gid` 时同样拒绝。
pub(crate) async fn instance_image(service: &Service, query: &InstanceImage) -> Result<Value> {
    ensure!(!query.instance_id.is_nil(), "实例标识无效");
    let id = query.instance_id;
    let guard = service.store.lock()?;
    let mut data = guard.read()?;
    ensure!(
        get(&data, id)?.instance.revision.to_string() == query.revision
            && data.pending_for(id).is_none(),
        "实例修订号已改变或仍有在途操作；请刷新实例后重试"
    );
    let (engine, engine_id) = service.engine(&data).await?;
    let observed = service
        .refresh(&engine, &guard, &mut data, id)
        .await?
        .context("实例还没有已创建的容器，无法核实其镜像；请先启动一次实例")?;
    // 以 Engine 实际观察和刷新后的持久状态共同确认已停止。
    ensure!(
        stopped(&observed)
            && matches!(
                get(&data, id)?.instance.state,
                State::Stopped | State::Exited
            ),
        "实例容器未确认已停止；不能核实镜像或发布模组"
    );
    ensure!(
        image::digest(&observed.image),
        "Engine 未返回实例容器的完整镜像 ID"
    );
    let metadata = engine
        .image_metadata(&observed.image)
        .await?
        .context("找不到实例当前镜像，无法核对其元数据")?;
    image::helper_policy(&metadata, &observed.image).map_err(|e| anyhow::anyhow!("{e}"))?;
    // 助手只能以原容器自己的运行用户执行镜像内程序；发布助手再核对它就是目标目录属主。
    let original = image::original_user(observed.user.as_deref(), &metadata.config);
    let (uid, gid) = image::numeric_user(original)
        .with_context(|| format!("无法核实原容器运行用户 {original:?} 的 uid:gid；不能代写"))?;
    Ok(
        json!({"instanceId":id,"engineId":engine_id,"imageId":observed.image,"user":format!("{uid}:{gid}")}),
    )
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Publication {
    task_id: Uuid,
    nonce: Uuid,
}

async fn recover_publication(service: &Service, original: &Publication) -> Result<()> {
    let _image = image_lock(service).map_err(|e| anyhow::anyhow!("{}", e.message))?;
    let record = Record::new_in(service, original.nonce, ROOT)?;
    let mut j = record.load()?.context("缺少原发布台账")?;
    ensure!(
        j.node == service.node
            && j.minecraft
            && j.task_id == original.task_id
            && j.nonce == original.nonce,
        "原发布台账与请求不一致"
    );
    if j.phase == Phase::Cleaned {
        return Ok(());
    }
    let (engine, id) = engine(service).await?;
    ensure!(j.engine_id == id, "不是原 Engine");
    let actual = inspect(&engine, &j).await?;
    verify_never_started(service.store.node_state(), &j, &actual)?;
    remove(&engine, &record, &mut j, &actual).await
}

// 0.2.15 在 runc 挂载失败时已记录 Starting，却没有真正执行容器程序。
pub(super) fn verify_never_started(
    node: &Path,
    j: &Journal,
    actual: &ContainerInspect,
) -> Result<()> {
    let state = &actual.state;
    ensure!(
        j.minecraft
            && j.phase == Phase::Starting
            && !j.stop_attempted
            && j.started_at.is_none()
            && j.container.as_ref() == Some(&actual.id)
            && state.status == "created"
            && !state.running
            && !state.paused
            && !state.restarting
            && !state.dead
            && state.started_at == "0001-01-01T00:00:00Z",
        "未证实原容器从未启动"
    );
    let data = node.join("minecraft-deployment-data");
    let staging = data.join("staging").join(j.task_id.to_string());
    let claim =
        read_json::<Run>(&staging.join("mc-helper-publish"), 8192)?.context("原认领缺失")?;
    let receipt =
        read_json::<Value>(&staging.join("publication.json"), 8192)?.context("原提交凭据缺失")?;
    let task = read_json::<Value>(
        &data.join("mods").join(format!("task-{}.json", j.task_id)),
        262144,
    )?
    .context("原安装记录缺失")?;
    let leases = Store::new(node).lock()?;
    let lease = leases.get(j.task_id).context("原租约缺失")?;
    ensure!(
        claim.valid()
            && matches!(claim.stage, Stage::PublishMod)
            && claim.nonce == j.nonce
            && claim.task_id == j.task_id
            && claim.engine_id == j.engine_id
            && claim.expected_image_id == j.image
            && claim.directory == lease.scope.path()
            && lease.instance.is_some()
            && task["target"]["mode"] == "docker"
            && task["target"]["instanceId"] == json!(lease.instance)
            && task["target"]["directory"] == json!(claim.directory)
            && task["root"] == json!(lease.scope)
            && task["taskId"] == json!(j.task_id)
            && task["writer"]["nonce"] == json!(j.nonce)
            && task["writer"]["review"] == false
            && task["writer"]["candidate"]["taskId"] == json!(j.task_id)
            && task["proof"].is_null()
            && receipt
                == json!({"taskId":j.task_id,"nonce":j.nonce,"status":"prepared","identity":null}),
        "原任务、占用或未提交凭据无法核实"
    );
    Ok(())
}
fn unknown() -> BridgeError {
    BridgeError::new(
        "helperUnknown",
        "[MC_HELPER_UNKNOWN] 未确认原 Minecraft helper 已停止并清理；请核对原任务，不要重发",
    )
}

async fn run(
    service: &Service,
    request: &Run,
    stream: &mut BridgeStream,
) -> Result<Value, BridgeError> {
    let _image = image_lock(service).map_err(image_error)?;
    let (engine, id) = engine(service)
        .await
        .map_err(|_| BridgeError::new("imageUnavailable", UNAVAILABLE))?;
    if id != request.engine_id {
        return Err(BridgeError::new("imageChanged", CHANGED));
    }
    // 带部署记录按准确标签核实项目镜像；没有部署记录时请求给出的是实例自身容器的镜像 ID，
    // 发布助手会核对它与原容器一致，创建前再按 ID 核实。
    let selector = if request.java_major.is_some() {
        MinecraftImage::Reference(IMAGE)
    } else {
        MinecraftImage::Id(&request.expected_image_id)
    };
    let image = match selector {
        MinecraftImage::Reference(reference) => {
            verified_image(&engine, reference, Some(&request.expected_image_id))
                .await
                .map_err(image_error)?
        }
        MinecraftImage::Id(id) => id.to_owned(),
    };
    let before_create = |_| {
        BridgeError::new(
            "helperFailed",
            "[MC_HELPER_FAILED] 无法核对目标目录、安装器或原 Minecraft helper 台账；未创建容器，请核对后重试",
        )
    };
    let node = service.store.node_state();
    let record = Record::new_in(service, request.nonce, ROOT).map_err(before_create)?;
    if record.load().map_err(before_create)?.is_some()
        || has_unfinished(node).map_err(before_create)?
    {
        return Err(unknown());
    }
    let mut journal = Journal {
        node: service.node,
        task_id: request.task_id,
        nonce: request.nonce,
        account_id: None,
        minecraft: true,
        engine_id: id,
        image,
        container: None,
        started_at: None,
        phase: Phase::Creating,
        stop_attempted: false,
    };
    let labels = BTreeMap::from([
        (NODE.into(), service.node.to_string()),
        (NONCE.into(), journal.nonce.to_string()),
        (TASK.into(), journal.task_id.to_string()),
    ]);
    let meta = fs::symlink_metadata(node).map_err(|e| before_create(e.into()))?;
    let writer = if matches!(request.stage, Stage::PublishMod) {
        Some(writer::Writer::open(service, request).await.map_err(|e| {
            BridgeError::new("writerUnavailable", format!("受管发布前核对失败：{e:#}"))
        })?)
    } else {
        None
    };
    let wire = match &writer {
        Some(writer) => writer.wire(request, labels),
        None => request.wire(node, &service.socket, labels, meta.uid(), meta.gid()),
    }
    .map_err(before_create)?;
    {
        let guard = service
            .store
            .lock()
            .map_err(|_| before_create(anyhow::anyhow!("store")))?;
        let current = guard
            .read()
            .map_err(|_| before_create(anyhow::anyhow!("store")))?;
        if current.retiring
            || current.engine.as_ref().is_some_and(|binding| {
                binding.id != journal.engine_id || binding.socket_path != service.socket
            })
        {
            return Err(BridgeError::new("imageChanged", CHANGED));
        }
        service
            .store
            .ensure_marker()
            .map_err(|_| before_create(anyhow::anyhow!("store")))?;
        record.save(&journal).map_err(before_create)?;
    }
    let created = match engine
        .create_minecraft(&format!("gsm-minecraft-{}", journal.nonce), selector, &wire)
        .await
    {
        Ok(created) => created,
        Err(crate::engine::EngineError::Connect(reason)) => {
            record
                .phase(&mut journal, Phase::Cleaned)
                .map_err(|_| unknown())?;
            return Err(image_error(Fault::unavailable(if reason == CHANGED {
                CHANGED
            } else {
                UNAVAILABLE
            })));
        }
        Err(_) => {
            let _ = reconcile_record(service, record, request.nonce, true).await;
            return Err(unknown());
        }
    };
    journal.container = Some(created.id);
    let result = execute(
        service,
        &engine,
        request,
        &record,
        &mut journal,
        stream,
        writer.as_ref(),
    )
    .await;
    let (exit, cancelled, timed_out) = match result {
        Ok(result) => result,
        Err(_) => {
            // 只对原容器做身份核对和回收，不再次创建或启动。
            if reconcile_record(service, record, request.nonce, true)
                .await
                .is_err()
            {
                return Err(unknown());
            }
            return Err(BridgeError::new(
                "helperFailed",
                "[MC_HELPER_FAILED] Minecraft helper 未完成；已清理原容器，请核对任务和目录后重试",
            ));
        }
    };
    Ok(
        json!({"taskId":request.task_id,"nonce":request.nonce,"engineId":request.engine_id,
        "expectedImageId":request.expected_image_id,"javaMajor":request.java_major,"exit":exit,
        "cancelled":cancelled,"timedOut":timed_out,"cleaned":true}),
    )
}

async fn execute(
    service: &Service,
    engine: &Engine,
    request: &Run,
    record: &Record,
    journal: &mut Journal,
    stream: &mut BridgeStream,
    writer: Option<&writer::Writer>,
) -> Result<(i64, bool, bool)> {
    record.phase(journal, Phase::Created)?;
    let container = inspect(engine, journal).await?;
    if let Some(w) = writer {
        w.inspect(&container)?;
        w.verify(service, request).await?;
    }
    let mut attach = engine.attach(&container.id, writer.is_some()).await?;
    record.phase(journal, Phase::Starting)?;
    engine.start(&container.id).await?;
    let container = inspect(engine, journal).await?;
    journal.started_at = start_time(&container.state.started_at)
        .map_err(|failure| anyhow::anyhow!(failure.message))?;
    ensure!(
        journal.started_at.is_some(),
        "未确认 Minecraft helper 启动代次"
    );
    record.phase(journal, Phase::Started)?;
    let mut inode = None;
    let result = tokio::time::timeout(
        Duration::from_secs(request.timeout_seconds),
        async {
            if let Some(w) = writer {
                w.inspect(&container)?;
                tokio::select! {
                    biased;
                    control = stream.incoming() => match control? {
                        Some(BridgeMessage::Event(event)) if event.len()==1 && event.get("cancel")==Some(&Value::Bool(true)) => return Ok(true),
                        _ => anyhow::bail!("发布前原调用已断开"),
                    },
                    ready = w.authorize(service, request, &mut attach) => inode = ready?,
                }
            }
            wait_helper(&mut attach, stream).await
        },
    )
    .await;
    drop(attach);
    let timed_out = result.is_err();
    let cancelled = matches!(result, Ok(Ok(true)));
    if !matches!(result, Ok(Ok(false))) {
        stop_if_live(engine, record, journal).await?;
    }
    let terminal = confirmed_exit(engine, journal).await?;
    if let Some(w) = writer
        && let Some(ino) = inode
    {
        w.finish(request, ino, terminal.state.exit_code)?;
    }
    remove(engine, record, journal, &terminal).await?;
    Ok((terminal.state.exit_code, cancelled, timed_out))
}

async fn wait_helper(
    attach: &mut (impl AsyncReadExt + Unpin),
    stream: &mut impl HelperStream,
) -> Result<bool> {
    let mut bytes = [0; 8192];
    loop {
        tokio::select! {
            n = attach.read(&mut bytes) => { if n? == 0 { return Ok(false); } }
            control = stream.incoming() => match control? {
                Some(BridgeMessage::Event(event)) if event.len() == 1 && event.get("cancel") == Some(&Value::Bool(true)) => return Ok(true),
                _ => anyhow::bail!("Minecraft helper 失去原调用或收到无效取消指令"),
            }
        }
    }
}

pub(crate) fn has_unfinished(state: &Path) -> Result<bool> {
    has_record_in(state, ROOT, |journal| journal.phase != Phase::Cleaned)
}

pub(crate) async fn recover(service: &Service) {
    let Ok(files) = fs::read_dir(service.store.node_state().join(ROOT)) else {
        return;
    };
    // 与 helper 及镜像维护按同序加锁；锁仍被原调用持有时不干扰它。
    let Ok(_tag) = image_lock(service) else {
        return;
    };
    for file in files.flatten() {
        let path = file.path();
        if path.extension().is_none_or(|ext| ext != "json") {
            continue;
        }
        let Some(nonce) = path
            .file_stem()
            .and_then(|name| name.to_str())
            .and_then(|name| Uuid::parse_str(name).ok())
        else {
            continue;
        };
        if let Ok(record) = Record::new_in(service, nonce, ROOT) {
            let _ = reconcile_record(service, record, nonce, true).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::sync::mpsc;

    #[test]
    fn recovery_requires_original_created_and_unapproved_claim() -> Result<()> {
        let fixture = tempfile::tempdir()?;
        let state = fixture.path();
        let task_id = Uuid::new_v4();
        let nonce = Uuid::new_v4();
        let instance = Uuid::new_v4();
        let game = state.join("game");
        fs::create_dir(&game)?;
        let scope = Scope::capture(&game)?;
        let leases = Store::new(state);
        leases.lock()?.claim(gsm_steam_maintenance::Lease {
            task: task_id,
            instance: Some(instance),
            scope: scope.clone(),
        })?;
        let data = state.join("minecraft-deployment-data");
        let staging = data.join("staging").join(task_id.to_string());
        let mods = data.join("mods");
        fs::create_dir_all(&staging)?;
        fs::create_dir_all(&mods)?;
        let id = "d".repeat(64);
        let image = format!("sha256:{}", "a".repeat(64));
        let j = Journal {
            node: Uuid::new_v4(),
            task_id,
            nonce,
            minecraft: true,
            engine_id: "fixture".into(),
            image: image.clone(),
            account_id: None,
            container: Some(id.clone()),
            started_at: None,
            stop_attempted: false,
            phase: Phase::Starting,
        };
        atomic(
            &mods,
            &mods.join(format!("task-{task_id}.json")),
            &serde_json::to_vec(
                &json!({"root":scope,"taskId":task_id,"target":{"mode":"docker","instanceId":instance,"directory":game},"writer":{"nonce":nonce,"review":false,"candidate":{"taskId":task_id}},"proof":null}),
            )?,
        )?;
        atomic(
            &staging,
            &staging.join("mc-helper-publish"),
            &serde_json::to_vec(
                &json!({"taskId":task_id,"nonce":nonce,"engineId":"fixture","expectedImageId":image,"directory":game,"javaMajor":21,"timeoutSeconds":120,"stage":{"kind":"publishMod"}}),
            )?,
        )?;
        let receipt = |status: &str| -> Result<()> {
            atomic(
                &staging,
                &staging.join("publication.json"),
                &serde_json::to_vec(
                    &json!({"taskId":task_id,"nonce":nonce,"status":status,"identity":null}),
                )?,
            )
        };
        let original = ContainerInspect {
            id,
            image,
            labels: Default::default(),
            tty: true,
            open_stdin: true,
            stdin_once: true,
            auto_remove: false,
            user: Some("0:0".into()),
            isolated: true,
            cpuset_cpus: String::new(),
            network_mode: "none".into(),
            limits: Default::default(),
            mounts: None,
            state: serde_json::from_value(
                json!({"Status":"created","Running":false,"Paused":false,"Restarting":false,"Dead":false,"OOMKilled":false,"StartedAt":"0001-01-01T00:00:00Z","FinishedAt":"0001-01-01T00:00:00Z","ExitCode":128,"Error":"挂载失败"}),
            )?,
        };
        assert!(verify_never_started(state, &j, &original).is_err());
        receipt("committing")?;
        assert!(verify_never_started(state, &j, &original).is_err());
        receipt("prepared")?;
        verify_never_started(state, &j, &original)?;
        for change in [
            |c: &mut ContainerInspect| c.id = "b".repeat(64),
            |c: &mut ContainerInspect| c.state.running = true,
            |c: &mut ContainerInspect| c.state.started_at.clear(),
            |c: &mut ContainerInspect| c.state.status = "exited".into(),
        ] {
            let mut other = original.clone();
            change(&mut other);
            assert!(verify_never_started(state, &j, &other).is_err());
        }
        leases.lock()?.release(task_id, &scope)?;
        assert!(verify_never_started(state, &j, &original).is_err());
        Ok(())
    }

    #[test]
    fn fixed_helper_mounts_stage_and_probe_are_disjoint() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let state = temp.path().join("node");
        let directory = temp.path().join("world data");
        fs::create_dir(&directory)?;
        let task_id = Uuid::new_v4();
        let staging = state
            .join("minecraft-deployment-data/staging")
            .join(task_id.to_string());
        fs::create_dir_all(&staging)?;
        fs::write(staging.join("installer.jar"), b"fixture")?;
        let socket = state.join("engine.sock");
        let _socket = std::os::unix::net::UnixListener::bind(&socket)?;
        let meta = fs::metadata(&state)?;
        let mut run = Run {
            task_id,
            nonce: Uuid::new_v4(),
            engine_id: "fixture".into(),
            expected_image_id: format!("sha256:{}", "a".repeat(64)),
            directory,
            java_major: Some(21),
            stage: Stage::Fabric {
                minecraft_version: "1.21.4".into(),
                loader: "0.16.9".into(),
            },
            timeout_seconds: 30,
        };
        assert!(run.valid());
        let labels = BTreeMap::new();
        let wire = run.wire(&state, &socket, labels.clone(), meta.uid(), meta.gid())?;
        assert_eq!(
            wire["Cmd"].as_array().unwrap()[3..],
            json!([
                "/usr/local/bin/java21",
                "21",
                "-jar",
                "/tmp/gsm-installer.jar",
                "server",
                "-dir",
                "/data",
                "-mcversion",
                "1.21.4",
                "-loader",
                "0.16.9",
                "-downloadMinecraft"
            ])
            .as_array()
            .unwrap()[..]
        );
        assert_eq!(wire["Image"], run.expected_image_id);
        assert_eq!(wire["HostConfig"]["Mounts"].as_array().unwrap().len(), 2);
        assert_eq!(wire["HostConfig"]["Mounts"][0]["ReadOnly"], false);
        assert_eq!(wire["HostConfig"]["Mounts"][1]["ReadOnly"], true);
        run.stage = Stage::Forge;
        assert_eq!(
            run.wire(&state, &socket, labels.clone(), meta.uid(), meta.gid())?["Cmd"][7],
            "--installServer"
        );
        run.directory = state.clone();
        assert!(
            run.wire(&state, &socket, labels.clone(), meta.uid(), meta.gid())
                .is_err()
        );
        run.stage = Stage::Probe;
        let probe = run.wire(&state, &socket, labels, meta.uid(), meta.gid())?;
        assert_eq!(probe["HostConfig"]["Mounts"], json!([]));
        assert_eq!(probe["HostConfig"]["NetworkMode"], "none");
        assert_eq!(probe["Cmd"].as_array().unwrap().len(), 5);
        run.java_major = Some(24);
        assert!(!run.valid());
        Ok(())
    }

    #[test]
    fn only_standalone_publication_may_omit_the_java_major() -> Result<()> {
        let run = |java_major: Option<u32>, stage: Stage| Run {
            task_id: Uuid::new_v4(),
            nonce: Uuid::new_v4(),
            engine_id: "fixture".into(),
            expected_image_id: format!("sha256:{}", "a".repeat(64)),
            directory: PathBuf::from("/srv/game"),
            java_major,
            stage,
            timeout_seconds: 120,
        };
        assert!(run(Some(21), Stage::PublishMod).valid());
        // 没有部署记录的受管发布：镜像由实例决定，不固定 Java 主版本。
        assert!(run(None, Stage::PublishMod).valid());
        assert!(!run(Some(24), Stage::PublishMod).valid());
        let installer = || Stage::Fabric {
            minecraft_version: "1.21.4".into(),
            loader: "0.16.9".into(),
        };
        assert!(run(Some(21), installer()).valid());
        assert!(!run(None, installer()).valid());
        assert!(!run(None, Stage::Probe).valid());
        assert!(!run(None, Stage::Forge).valid());
        // 没有部署记录也必须给出 Engine、完整镜像 ID 与固定超时。
        let mut missing = run(None, Stage::PublishMod);
        missing.expected_image_id = "minecraft:latest".into();
        assert!(!missing.valid());
        missing.expected_image_id = format!("sha256:{}", "a".repeat(64));
        missing.timeout_seconds = 60;
        assert!(!missing.valid());
        missing.timeout_seconds = 120;
        missing.directory = PathBuf::from("relative");
        assert!(!missing.valid());
        // 线上格式：省略或 null 都是没有部署记录，带记录时仍为数字。
        let wire = |java: Option<Value>| {
            let mut body = json!({"taskId":Uuid::new_v4(),"nonce":Uuid::new_v4(),
                "engineId":"fixture","expectedImageId":format!("sha256:{}", "a".repeat(64)),
                "directory":"/srv/game","stage":{"kind":"publishMod"},"timeoutSeconds":120});
            if let Some(java) = java {
                body["javaMajor"] = java;
            }
            serde_json::from_value::<Run>(body).unwrap().java_major
        };
        assert_eq!(wire(None), None);
        assert_eq!(wire(Some(json!(null))), None);
        assert_eq!(wire(Some(json!(21))), Some(21));
        assert!(serde_json::from_value::<Run>(json!({"taskId":Uuid::new_v4(),"nonce":Uuid::new_v4(),
            "engineId":"fixture","expectedImageId":format!("sha256:{}", "a".repeat(64)),
            "directory":"/srv/game","javaMajor":"21","stage":{"kind":"publishMod"},"timeoutSeconds":120}))
        .is_err());
        Ok(())
    }

    struct FakeControl(mpsc::Receiver<BridgeMessage>);
    impl HelperStream for FakeControl {
        async fn output(&mut self, _data: Vec<u8>) -> Result<()> {
            panic!("不得转发输出")
        }
        async fn incoming(&mut self) -> Result<Option<BridgeMessage>> {
            Ok(self.0.recv().await)
        }
    }

    #[tokio::test]
    async fn cancellation_during_helper_output_is_distinct_from_exit_and_disconnect() -> Result<()>
    {
        let (mut attach, mut other) = tokio::io::duplex(64);
        let (send, recv) = mpsc::channel(1);
        let mut control = FakeControl(recv);
        let (_, observed) = tokio::join!(
            async {
                other.write_all(&[1u8; 128]).await.unwrap();
                send.send(BridgeMessage::Event(Object::from_iter([(
                    "cancel".into(),
                    json!(true),
                )])))
                .await
                .unwrap();
            },
            wait_helper(&mut attach, &mut control)
        );
        assert!(observed?);
        drop(send);
        assert!(wait_helper(&mut attach, &mut control).await.is_err());
        Ok(())
    }
}
