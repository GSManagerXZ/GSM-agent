//! 目录、发布及恢复由本插件负责。来源授权和发行元数据由 Panel 后端解析。
mod files;
mod install;
#[cfg(test)]
mod tests;

use crate::{
    deploy,
    model::{Core, RuntimeSelection, error, invalid},
    paths,
    state::{Eula, Record, Status, Store},
};
use anyhow::{Context, Result, bail, ensure};
use files::{Directory, Entry};
use gsm_plugin_sdk::{BridgeMessage, CallCode, CallError, TaskContext, TaskState};
use gsm_steam_maintenance::protocol::{self, CheckRequest, MinecraftCheck};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    path::PathBuf,
    sync::Mutex,
    time::{Duration, Instant},
};
use uuid::Uuid;

const MAX_SIZE: u64 = 256 * 1024 * 1024;
fn failure(e: CallError) -> anyhow::Error {
    anyhow::anyhow!("{}", e.message)
}
fn unavailable(e: anyhow::Error) -> CallError {
    let detail = format!("{e:#}");
    if detail.starts_with("[MC_MOD_DIR_DENIED]")
        || detail.starts_with("[MC_MOD_DOCKER_WRITER_UNAVAILABLE]")
    {
        return error(CallCode::Unavailable, detail);
    }
    error(
        CallCode::Unavailable,
        format!("[MC_MOD_CHECK] {e:#}；请核对后重试"),
    )
}
fn unknown(e: anyhow::Error) -> CallError {
    error(
        CallCode::OutcomeUnknown,
        format!("[MC_MOD_REVIEW] {e:#}；请按原任务号查证，不要重发"),
    )
}
fn decode<T: DeserializeOwned>(v: Value) -> Result<T, CallError> {
    serde_json::from_value(v)
        .map_err(|_| invalid("模组请求缺少字段或类型不匹配，请按当前能力表重新提交"))
}

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Target {
    instance_id: Uuid,
    revision: String,
    deployment_task_id: Uuid,
    mode: String,
    directory: PathBuf,
    core: Core,
    minecraft_version: String,
    build: String,
}
impl Target {
    fn folder(&self) -> &'static str {
        if self.core == Core::Paper {
            "plugins"
        } else {
            "mods"
        }
    }
    fn validate(&self) -> Result<()> {
        ensure!(
            !self.instance_id.is_nil()
                && !self.deployment_task_id.is_nil()
                && self.revision.parse::<u64>().is_ok_and(|v| v > 0),
            "缺少实例、部署任务或有效修订号"
        );
        ensure!(
            matches!(self.mode.as_str(), "native" | "pty")
                || (cfg!(target_os = "linux") && self.mode == "docker"),
            "平台或运行方式不支持"
        );
        ensure!(
            self.core != Core::Vanilla
                && !self.build.is_empty()
                && !self.minecraft_version.is_empty(),
            "原版或未核实加载器构建不能安装模组"
        );
        ensure!(
            paths::normalize(&self.directory).map_err(failure)? == self.directory,
            "部署目录不一致"
        );
        Ok(())
    }
    fn check(&self, record: &Record) -> Result<MinecraftCheck> {
        ensure!(
            record.directory == self.directory
                && record.core == self.core
                && record.minecraft_version == self.minecraft_version
                && record.build.as_ref() == Some(&self.build)
                && record.task_id.as_ref() == Some(&self.deployment_task_id.to_string())
                && record.status == Status::Deployed
                && record.eula == Eula::Accepted,
            "节点部署记录与原任务、版本或加载器不符"
        );
        ensure!(
            record.artifact.sha256.is_some()
                && record.artifact.size > 0
                && deploy::verify_artifact(&self.directory, &record.artifact),
            "启动产物或摘要不可核实"
        );
        let config = &record.template.as_ref().context("缺少部署启动定义")?["input"]["config"];
        let (environment_id, engine_id, program, args) = match &record.runtime {
            Some(RuntimeSelection::Image { engine_id, .. }) if self.mode == "docker" => {
                let mut argv: Vec<String> = serde_json::from_value(config["args"].clone())?;
                ensure!(!argv.is_empty(), "缺少容器启动参数");
                (None, Some(engine_id.clone()), argv.remove(0), argv)
            }
            Some(RuntimeSelection::Image { .. }) => bail!("部署方式不是原生"),
            native => {
                ensure!(self.mode != "docker", "部署方式不是 Docker");
                let id = match native {
                    Some(RuntimeSelection::ManagedJdk { environment_id }) => Some(*environment_id),
                    _ => None,
                };
                (
                    id,
                    None,
                    serde_json::from_value(config["program"].clone())?,
                    serde_json::from_value(config["args"].clone())?,
                )
            }
        };
        ensure!(
            args.windows(2)
                .any(|w| w[0] == "-jar" && w[1] == record.artifact.file)
                || (self.core == Core::Forge
                    && args.contains(&format!("@{}", record.artifact.file))),
            "部署启动定义没有引用已核实的服务端产物"
        );
        Ok(MinecraftCheck {
            mode: self.mode.clone(),
            program,
            args,
            environment_id,
            engine_id,
        })
    }
}

#[derive(Deserialize, Clone)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Dependency {
    project_id: String,
    version_id: Option<String>,
}
#[derive(Deserialize, Clone)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Release {
    source: String,
    project_id: String,
    version_id: String,
    file_id: String,
    name: String,
    size: u64,
    algorithm: String,
    digest: String,
    minecraft_version: String,
    loader: Core,
    server_side: bool,
    required: Vec<Dependency>,
    conflicts: Vec<Dependency>,
}
fn token(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 128
        && s.bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"._+-".contains(&c))
}
impl Release {
    fn validate(&self, t: &Target) -> Result<()> {
        ensure!(
            matches!(self.source.as_str(), "modrinth" | "curseforge")
                && [&self.project_id, &self.version_id, &self.file_id]
                    .iter()
                    .all(|s| token(s)),
            "上游未提供合法发行文件标识"
        );
        ensure!(
            self.loader == t.core
                && self.minecraft_version == t.minecraft_version
                && self.server_side,
            "发行文件版本、加载器或服务端兼容性不符"
        );
        ensure!(
            self.required.len() <= 128
                && self.conflicts.len() <= 128
                && self
                    .required
                    .iter()
                    .chain(&self.conflicts)
                    .all(|d| token(&d.project_id) && d.version_id.as_deref().is_none_or(token)),
            "依赖或冲突标识不完整"
        );
        let n = &self.name;
        ensure!(
            n.len() > 4
                && n.len() <= 255
                && n.to_ascii_lowercase().ends_with(".jar")
                && !n.contains(['/', '\\', ':', '?', '*', '"', '<', '>', '|'])
                && !n.chars().any(char::is_control),
            "JAR 名称必须是单个文件名，不得含路径或数据流"
        );
        let stem = n.split('.').next().unwrap().trim_end().to_ascii_uppercase();
        ensure!(
            !matches!(
                stem.as_str(),
                "CON" | "AUX" | "PRN" | "NUL" | "CONIN$" | "CONOUT$"
            ) && !["COM", "LPT"]
                .iter()
                .any(|p| stem
                    .strip_prefix(p)
                    .is_some_and(|v| v.chars().count() == 1 && "123456789¹²³".contains(v))),
            "不能将 JAR 写入设备名"
        );
        let len = match self.algorithm.as_str() {
            "sha1" => 40,
            "sha256" => 64,
            "sha512" => 128,
            _ => bail!("缺少可核验的上游摘要"),
        };
        ensure!(
            (1..=MAX_SIZE).contains(&self.size)
                && self.digest.len() == len
                && self.digest.bytes().all(|c| c.is_ascii_hexdigit()),
            "上游文件大小或摘要格式无效"
        );
        Ok(())
    }
    fn dependencies(&self, entries: &[Entry]) -> Result<()> {
        let present = |d: &Dependency| {
            entries
                .iter()
                .filter_map(|e| e.installed.as_ref())
                .any(|p| {
                    p.source == self.source
                        && p.project_id == d.project_id
                        && d.version_id.as_ref().is_none_or(|v| v == &p.version_id)
                })
        };
        for d in &self.required {
            ensure!(present(d), "未核实必需依赖 {}，请先单独安装", d.project_id)
        }
        for d in &self.conflicts {
            ensure!(
                !present(d),
                "存在不兼容项目 {}，不替换已有文件",
                d.project_id
            )
        }
        for p in entries.iter().filter_map(|e| e.installed.as_ref()) {
            if p.source == self.source && p.project_id == self.project_id {
                ensure!(
                    p.version_id == self.version_id
                        && p.file_id == self.file_id
                        && p.name == self.name,
                    "项目已安装其他文件或版本，不自动替换"
                );
            }
        }
        Ok(())
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Prepare {
    target: Target,
    snapshot: String,
    file: Release,
    url: String,
    request_id: String,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Ticket {
    ticket_id: Uuid,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Original {
    task_id: Uuid,
    request_id: String,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct List {
    target: Target,
}

#[derive(Default)]
pub(crate) struct Tickets(Mutex<HashMap<Uuid, (Instant, Prepare)>>);
impl Tickets {
    fn issue(&self, p: Prepare) -> Result<Value> {
        p.target.validate()?;
        p.file.validate(&p.target)?;
        ensure!(
            p.url.len() <= 8192
                && p.url
                    .strip_prefix("https://")
                    .and_then(|s| s.split_once('/'))
                    .is_some_and(|(host, path)| !host.is_empty()
                        && !host.contains(['@', '?', '#'])
                        && !path.is_empty())
                && !p.url.contains(['#', '\\'])
                && !p.url.chars().any(|c| c.is_whitespace() || c.is_control()),
            "未提供合法的 HTTPS 发行文件地址"
        );
        ensure!(
            p.snapshot.len() == 64
                && p.snapshot.bytes().all(|c| c.is_ascii_hexdigit())
                && !p.request_id.trim().is_empty()
                && p.request_id.len() <= 256,
            "缺少原请求号或清单快照"
        );
        let mut map = self.0.lock().unwrap();
        let now = Instant::now();
        map.retain(|_, (until, _)| *until > now);
        ensure!(map.len() < 128, "待领取文件过多，请稍后重试");
        let id = Uuid::new_v4();
        map.insert(id, (now + Duration::from_secs(120), p));
        Ok(json!({"ticketId":id,"expiresInSeconds":120}))
    }
    fn take(&self, id: Uuid, request: &str) -> Result<Prepare> {
        let mut map = self.0.lock().unwrap();
        ensure!(
            map.get(&id)
                .is_some_and(|(until, p)| *until > Instant::now() && p.request_id == request),
            "文件票据过期、已消费、换代或请求号不符，未安装"
        );
        Ok(map.remove(&id).unwrap().1)
    }
}

fn snapshot(
    t: &Target,
    root: &Directory,
    dir: Option<&Directory>,
    list: &[Entry],
) -> Result<String> {
    Ok(hex::encode(Sha256::digest(serde_json::to_vec(&(
        t,
        &root.scope,
        dir.map(|d| &d.scope),
        list,
    ))?)))
}
async fn deployment(store: &Store, t: &Target, ctx: &TaskContext) -> Result<MinecraftCheck> {
    let record = store
        .record(&t.directory)
        .map_err(failure)?
        .context("此目录没有本节点的 Minecraft 部署记录")?;
    let task = ctx
        .tasks
        .get(t.deployment_task_id.to_string())
        .await
        .context("无法取得原部署任务")?;
    ensure!(
        task.plugin_id == crate::worker::ID
            && task.action == crate::worker::DEPLOY
            && task.state == TaskState::Succeeded,
        "未确认原 Minecraft 部署成功"
    );
    let out = Value::Object(task.output.context("缺少原部署结果")?);
    ensure!(
        out["status"] == "deployed"
            && out["directory"] == json!(t.directory)
            && out["core"] == json!(t.core)
            && out["minecraftVersion"] == t.minecraft_version
            && out["build"] == t.build
            && out["artifact"]["sha256"] == json!(record.artifact.sha256)
            && out["artifact"]["file"] == record.artifact.file
            && out["runtime"] == json!(record.runtime)
            && out["instanceTemplate"] == json!(record.template),
        "原部署成功回执与节点记录不一致"
    );
    t.check(&record)
}
async fn stopped(
    ctx: &TaskContext,
    task: Uuid,
    t: &Target,
    check: &MinecraftCheck,
) -> Result<bool> {
    let mut docker_writer = false;
    let owner = if t.mode == "docker" {
        protocol::DOCKER
    } else {
        protocol::NATIVE
    };
    for provider in [protocol::NATIVE, protocol::DOCKER] {
        if provider == protocol::DOCKER && !cfg!(target_os = "linux") {
            continue;
        }
        let owns = provider == owner;
        let req = CheckRequest {
            task_id: task,
            instance_id: owns.then_some(t.instance_id),
            revision: owns.then(|| t.revision.clone()),
            minecraft: owns.then(|| check.clone()),
        };
        let reply = tokio::time::timeout(Duration::from_secs(15), async {
            let mut stream = ctx
                .bridge
                .open(
                    provider,
                    protocol::MAINTENANCE,
                    protocol::VERSION,
                    "check",
                    json!(req).as_object().unwrap().clone(),
                )
                .await?;
            let Some(BridgeMessage::Event(event)) = stream.recv().await? else {
                return Ok(false);
            };
            let confirmed = event.get("safe") == Some(&Value::Bool(true))
                && (!owns || event.get("minecraftChecked") == Some(&Value::Bool(true)));
            if owns && provider == protocol::DOCKER {
                docker_writer = event.get("modWriterBind") == Some(&Value::Bool(true));
            }
            Ok::<_, gsm_plugin_sdk::BridgeError>(confirmed && stream.recv().await?.is_none())
        })
        .await
        .context("实例维护核验超时")?
        .map_err(|e| {
            let reason = match e.code.as_str() {
                "missing" => "未安装",
                "disabled" => "未启用",
                "notReady" => "未就绪",
                "invalidArgument" | "incompatible" => "维护检查版本不兼容",
                _ => "无法确认实例已停止、启动定义、修订号和目录独占状态",
            };
            anyhow::anyhow!("{provider}：{reason}")
        })?;
        ensure!(
            reply,
            "{provider} 未确认支持当前维护检查，请更新插件并核对运行代次"
        );
    }
    Ok(docker_writer)
}

pub(crate) async fn handle(
    store: &Store,
    tickets: &Tickets,
    action: &str,
    request: String,
    input: Value,
    ctx: &TaskContext,
) -> Result<Value, CallError> {
    if action == "mods.prepare" {
        return tickets
            .issue(decode(input)?)
            .map_err(|e| invalid(format!("[MC_MOD_INPUT] {e}")));
    }
    let task = crate::docker::task_id(ctx)?;
    match action {
        "mods.list" => {
            let List { target: t } = decode(input)?;
            t.validate().map_err(unavailable)?;
            let _lock = store.lock(&t.directory)?;
            let root = Directory::open(&t.directory).map_err(unavailable)?;
            deployment(store, &t, ctx).await.map_err(unavailable)?;
            let dir = root.child(t.folder(), false).map_err(unavailable)?;
            let list = files::inventory(store, &t, dir.as_ref()).map_err(unavailable)?;
            let snap = snapshot(&t, &root, dir.as_ref(), &list).map_err(unavailable)?;
            root.verify().map_err(unavailable)?;
            let result = json!({"target":t,"folder":t.folder(),"snapshot":snap,"entries":list});
            if result.to_string().len() > 256 * 1024 {
                return Err(error(
                    CallCode::ResourceExhausted,
                    "清单超过任务回执上限，无法完整核对；请整理目录后重试",
                ));
            }
            Ok(result)
        }
        "mods.install" => {
            let ticket: Ticket = decode(input)?;
            let p = tickets
                .take(ticket.ticket_id, &request)
                .map_err(unavailable)?;
            install::run(store, task, p, ctx).await
        }
        "mods.reconcile" => {
            let old: Original = decode(input)?;
            let original = ctx
                .tasks
                .get(old.task_id.to_string())
                .await
                .map_err(|_| invalid("原安装任务无法核实，不要重发"))?;
            if original.action != "mods.install"
                || original.plugin_id != crate::worker::ID
                || original.request_id != old.request_id
                || matches!(original.state, TaskState::Queued | TaskState::Running)
            {
                return Err(invalid("原安装任务键不符或仍在运行，请先查询原任务"));
            }
            #[cfg(target_os = "linux")]
            install::recover_helper(store, &old, ctx)
                .await
                .map_err(unknown)?;
            install::recover(store, &old).map_err(unknown)
        }
        _ => Err(CallError::unknown_action()),
    }
}
