use crate::{
    archive::{
        Component, PinnedPackage, ReleaseManifest, SignatureStatus, Staged, VerifiedPackage,
        build_public_key,
        maintenance::UpdateRequest,
        policy::{self, OfflineSelection, PluginPolicy, SetupPayload},
        release_key_id,
    },
    platform::{Service, Status},
    plugin_policy::{self, Options, Target},
    state::{self, AGENT, Build, CLIENT, Files, Record, Transaction},
};
use anyhow::{Context, Result, bail, ensure};
use gsm_plugin_manifest::Manifest;
use serde::Deserialize;
use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::{OsStr, OsString},
    fs,
    path::{Path, PathBuf},
    process::Stdio,
    thread,
    time::{Duration, Instant},
};

pub const DOCKER_PLUGIN: &str = "process.docker";
pub const FILE_PLUGIN: &str = "file.manager";
#[cfg(target_os = "linux")]
use crate::platform::file_manager;
const READY_TIMEOUT: Duration = Duration::from_secs(70);
const IPC_MAJOR_V1: u32 = 1;
const OWNED_STATE: &[&str] = &[
    "node-identity.json",
    "connection-info.json",
    "active-node.json",
    "active-plugins.json",
    "agent.lock",
    "plugin-payload.lock",
];

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Health {
    pub node_id: String,
    pub boot_id: String,
    pub agent_version: String,
    pub build_id: String,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Plugin {
    pub plugin_id: String,
    pub plugin_version: String,
    pub digest: String,
    pub generation: Option<u64>,
    #[serde(default)]
    pub worker_generation: Option<u64>,
    pub ready: bool,
    #[serde(default = "legacy_enabled")]
    pub enabled: bool,
    #[serde(default)]
    pub manifest: Option<Manifest>,
    #[serde(default)]
    pub stopping_generations: Vec<u64>,
    #[serde(default)]
    pub uninstall_pending: bool,
    #[serde(default)]
    pub custom_reload: bool,
    #[serde(default)]
    pub config_path: Option<PathBuf>,
    #[serde(default)]
    pub problem: Option<String>,
}

fn legacy_enabled() -> bool {
    true
}

fn check_reloaded(before: &Plugin, after: &Plugin) -> Result<()> {
    ensure!(
        after.ready && after.enabled && !after.uninstall_pending && after.digest == before.digest,
        "重载后未确认同一插件包已就绪"
    );
    Ok(())
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PluginReply {
    #[serde(default)]
    boot_id: Option<String>,
    plugins: Vec<Plugin>,
}

#[derive(Deserialize)]
struct Preflight {
    compatible: bool,
}

type Plugins = BTreeMap<String, Plugin>;

pub struct Installation {
    pub service: Service,
    pub files: Files,
}

#[derive(Default)]
pub struct HostOptions {
    pub enable_docker: bool,
    #[cfg(target_os = "linux")]
    pub docker_plan: Option<crate::platform::RuntimePlan>,
    #[cfg(target_os = "linux")]
    pub engine: Option<Result<crate::platform::Engine, String>>,
    #[cfg(target_os = "linux")]
    pub files: Option<file_manager::Authorization>,
}

impl HostOptions {
    pub fn file_root(&self) -> Option<&Path> {
        #[cfg(target_os = "linux")]
        return self.files.as_ref().map(|plan| plan.root.as_path());
        #[cfg(windows)]
        None
    }

    #[cfg(target_os = "linux")]
    pub fn check(&self, service: &Service) -> Result<()> {
        if let Some(files) = &self.files {
            files.check(service.root())?;
        }
        if let Some(expected) = &self.engine {
            let actual = crate::platform::running_engine().map_err(|e| format!("{e:#}"));
            ensure!(
                &actual == expected,
                "默认 Docker 运行状态、套接字或组权限已变化，请重新选择组件：{}",
                actual.err().as_deref().unwrap_or("当前引擎与计划不符")
            );
        }
        if let Some(plan) = self.docker_plan {
            ensure!(
                service.plan_runtime(true)? == plan,
                "Docker 组权限条件已变化，请重新选择组件"
            );
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AccessDetails {
    pub endpoint: String,
    #[serde(default)]
    pub fingerprint: Option<String>,
    pub token: String,
}

impl Installation {
    pub fn new(service: Service) -> Self {
        let files = Files::new(service.root());
        Self { service, files }
    }

    pub fn overview(&self) -> Result<(Option<Record>, Plugins)> {
        let record = self.files.record()?;
        let plugins = match &record {
            Some(record) => self.plugins(&record.agent)?,
            None => BTreeMap::new(),
        };
        Ok((record, plugins))
    }

    pub(super) fn agent(
        &self,
        build: &Build,
        args: impl IntoIterator<Item = impl AsRef<OsStr>>,
    ) -> Result<Vec<u8>> {
        ensure!(
            state::directory(&self.files.root.join("bin"))?,
            "缺少程序目录"
        );
        self.files.verify_build(AGENT, build)?;
        let args: Vec<_> = args.into_iter().collect();
        let owner_operation = args.first().is_some_and(|arg| arg.as_ref() == "plugin")
            && args.get(1).is_some_and(|arg| {
                matches!(
                    arg.as_ref().to_str(),
                    Some("removal-preflight" | "uninstall")
                )
            });
        let mut command = if owner_operation {
            self.service.owner_command()?
        } else {
            self.service.agent_command()?
        };
        let output = command
            .args(args)
            .stdin(Stdio::null())
            .output()
            .context("无法调用已核验的 Agent 本机 CLI")?;
        ensure!(
            output.status.success(),
            "Agent 本机 CLI 失败（{}）：{}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        );
        Ok(output.stdout)
    }

    fn setup_payload(&self, build: &Build, operation: SetupPayload) -> Result<()> {
        use std::io::Write;
        self.files.verify_build(AGENT, build)?;
        let mut command = if matches!(
            operation,
            SetupPayload::Remove { .. } | SetupPayload::Cleanup { .. }
        ) {
            self.service.owner_command()?
        } else {
            self.service.agent_command()?
        };
        let data = serde_json::to_vec(&operation)?;
        ensure!(data.len() <= 16 * 1024, "受管载荷命令过大");
        command
            .arg(policy::SETUP_MUTATION)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        #[cfg(target_os = "linux")]
        let output = {
            use std::{
                net::Shutdown,
                os::{fd::OwnedFd, unix::net::UnixStream},
            };
            let (mut parent, child) = UnixStream::pair()?;
            parent.write_all(&data)?;
            parent.shutdown(Shutdown::Write)?;
            command.stdin(OwnedFd::from(child)).output()?
        };
        #[cfg(windows)]
        let output = {
            let mut child = command.stdin(Stdio::piped()).spawn()?;
            let write = child
                .stdin
                .take()
                .context("缺少受管载荷通道")?
                .write_all(&data);
            let output = child.wait_with_output()?;
            if output.status.success() {
                write?;
            }
            output
        };
        ensure!(
            output.status.success(),
            "受管 Agent 载荷事务失败（{}）：{}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        );
        Ok(())
    }

    pub fn apply_standard_mode(&self) -> Result<()> {
        let _installation = self.lock()?;
        self.no_pending()?;
        self.mark_standard_for(&self.need_record()?.agent)
    }

    fn mark_standard_for(&self, build: &Build) -> Result<()> {
        self.files.verify_build(AGENT, build)?;
        self.verify_standard_agent(&self.files.binary(AGENT))?;
        let _payload = policy::try_payload_lock(&self.service.state())?;
        ensure!(
            !crate::package_updater::has_pending(&self.service)?,
            "已有交接尚未对账，未设置新模式；请先从本机入口恢复原事务"
        );
        #[cfg(target_os = "linux")]
        crate::package_updater::quiesce(&self.service)?;
        crate::package_updater::deploy(&self.service)
            .context("未能部署同批标准模式独立更新执行器；尚未设置新模式")?;
        plugin_policy::mark_standard(Target::Agent, self.service.root())
    }

    pub fn health(&self, build: &Build) -> Result<Health> {
        let output = self.agent(build, ["health"])?;
        let health: Health =
            serde_json::from_slice(&output).context("Agent 未返回有效的就绪回执")?;
        ensure!(
            health.build_id == build.digest && health.agent_version == build.version,
            "连接到的节点不是已选择的 Agent 构建"
        );
        Ok(health)
    }

    pub(super) fn wait_ready(&self, build: &Build) -> Result<Health> {
        let deadline = Instant::now() + READY_TIMEOUT;
        loop {
            let error = match self.health(build) {
                Ok(health) if running(&self.service.status()?) => return Ok(health),
                Ok(_) => anyhow::anyhow!("系统未确认 Agent 已运行"),
                Err(error) => error,
            };
            if Instant::now() >= deadline
                || matches!(
                    self.service.status()?,
                    Status::Failed(_) | Status::Stopped | Status::Missing
                )
            {
                return Err(error).context("未通过真实 GetNodeInfo 就绪检查；可查看 Agent 日志");
            }
            thread::sleep(Duration::from_millis(200));
        }
    }

    pub fn rotate_token(&self) -> Result<()> {
        let _lock = self.lock()?;
        self.no_pending()?;
        let record = self.need_record()?;
        self.files.verify_build(AGENT, &record.agent)?;
        let status = self.service.status()?;
        let previous = match status {
            Status::Running { .. } => Some(self.health(&record.agent)?),
            Status::Stopped => None,
            Status::Missing => anyhow::bail!("Agent 服务登记已不存在，未修改连接令牌"),
            Status::Starting | Status::Stopping => {
                anyhow::bail!("Agent 正在切换运行状态；请稍后重试连接令牌轮换")
            }
            Status::Failed(reason) => {
                anyhow::bail!("Agent 运行状态异常（{reason}）；先恢复服务后再轮换令牌")
            }
        };
        if previous.is_some() {
            self.stop_checked()
                .context("无法确认 Agent 已停止，未轮换连接令牌")?;
        }
        let rotated = self.agent(&record.agent, ["rotate-token"]);
        if let Err(error) = rotated {
            if let Some(previous) = &previous {
                let restored = self
                    .service
                    .start()
                    .and_then(|()| self.wait_ready(&record.agent))
                    .and_then(|health| {
                        ensure!(health.node_id == previous.node_id, "恢复后节点身份不匹配");
                        Ok(())
                    });
                return Err(error).context(match restored {
                    Ok(()) => "Agent 令牌轮换命令失败，原子写入结果待核查；原 Agent 已恢复运行，请查看新接入信息后更新客户端",
                    Err(_) => "Agent 令牌轮换命令失败，写入与运行状态均待核查；Agent 未能恢复，请勿盲目重试",
                });
            }
            return Err(error).context("Agent 令牌轮换命令失败，原子写入结果待核查；节点保持停止，请从本机接入信息核对后再操作");
        }
        if let Some(previous) = &previous {
            if let Err(error) = self
                .service
                .start()
                .and_then(|()| self.wait_ready(&record.agent))
            {
                return Err(error).context(
                    "连接令牌已轮换，但 Agent 重启健康检查失败；请从安装管理入口查看状态和新接入信息",
                );
            }
            let health = self.health(&record.agent)?;
            ensure!(
                health.node_id == previous.node_id,
                "连接令牌已轮换且 Agent 已启动，但节点编号变化；请勿重新登记，先核查安装状态"
            );
        } else {
            ensure!(
                matches!(self.service.status()?, Status::Stopped),
                "连接令牌已轮换，但原已停止的 Agent 状态发生变化；请核查后再操作"
            );
        }
        Ok(())
    }

    pub fn resign_tls(&self) -> Result<()> {
        ensure!(
            !self.service.uses_external_tls(),
            "当前 Agent 使用外部 PEM 证书，安装器不能代外部 CA 签发；请先续签证书，再到「高级设置」导入新 PEM 证书对"
        );
        let _lock = self.lock()?;
        self.no_pending()?;
        let record = self.need_record()?;
        self.files.verify_build(AGENT, &record.agent)?;
        let (previous, old_fingerprint) = match self.service.status()? {
            Status::Running { .. } => {
                let (health, access) = self.access_details()?;
                (Some(health), access.fingerprint)
            }
            Status::Stopped => (None, None),
            Status::Missing => anyhow::bail!("Agent 服务登记已不存在，未修改 TLS 证书"),
            Status::Starting | Status::Stopping => {
                anyhow::bail!("Agent 正在切换运行状态；请稍后重试 TLS 证书签发")
            }
            Status::Failed(reason) => {
                anyhow::bail!("Agent 运行状态异常（{reason}）；先恢复服务后再签发证书")
            }
        };
        if previous.is_some() {
            self.stop_checked()
                .context("无法确认 Agent 已停止，未重新签发证书")?;
        }
        if let Err(error) = self.agent(&record.agent, ["resign-tls"]) {
            if let Some(previous) = &previous {
                let restored = self
                    .service
                    .start()
                    .and_then(|()| self.wait_ready(&record.agent))
                    .and_then(|health| {
                        ensure!(health.node_id == previous.node_id, "恢复后节点身份不匹配");
                        Ok(())
                    });
                return Err(error).context(match restored {
                    Ok(()) => "TLS 证书重签命令失败，原子写入结果待核查；原 Agent 已恢复运行",
                    Err(_) => "TLS 证书重签写入与运行状态待核查；Agent 未能恢复，请勿盲目重试",
                });
            }
            return Err(error)
                .context("TLS 证书重签结果待核查；原已停止的 Agent 保持停止，请先核对本机状态");
        }
        if let Some(previous) = &previous {
            let health = self
                .service
                .start()
                .and_then(|()| self.wait_ready(&record.agent))
                .context("TLS 证书已重签，但 Agent 重启或健康检查失败；请从本机入口核查状态")?;
            ensure!(
                health.node_id == previous.node_id,
                "证书重签后节点编号变化；请勿重新登记，先核查安装状态"
            );
            if self.service.transport().is_https() {
                let access = self.cached_access()?;
                ensure!(
                    old_fingerprint.as_deref() != access.fingerprint.as_deref(),
                    "Agent 已启动但 TLS 指纹未变化；证书结果待核查，请勿更新客户端指纹"
                );
            }
        } else {
            ensure!(
                matches!(self.service.status()?, Status::Stopped),
                "TLS 证书已重签，但原已停止的 Agent 状态发生变化；请核查后再操作"
            );
        }
        Ok(())
    }

    pub fn cached_access(&self) -> Result<AccessDetails> {
        let record = self.need_record()?;
        self.files.verify_build(AGENT, &record.agent)?;
        let output = self.agent(&record.agent, ["connection-info"])?;
        serde_json::from_slice(&output).context("Agent 未返回有效的本机接入信息")
    }

    pub fn access_details(&self) -> Result<(Health, AccessDetails)> {
        let record = self.need_record()?;
        ensure!(
            running(&self.service.status()?),
            "Agent 未运行，当前没有已验证的接入信息"
        );
        let health = self.health(&record.agent)?;
        let output = self.agent(&record.agent, ["connection-info"])?;
        let details: AccessDetails =
            serde_json::from_slice(&output).context("Agent 未返回有效的接入信息")?;
        Ok((health, details))
    }

    pub fn access(&self) -> Result<String> {
        let record = self.need_record()?;
        ensure!(
            running(&self.service.status()?),
            "Agent 未运行，当前没有已验证的接入信息"
        );
        self.health(&record.agent)?;
        let output = self.agent(&record.agent, ["connection-info"])?;
        let info: serde_json::Value =
            serde_json::from_slice(&output).context("Agent 未返回有效的接入信息")?;
        Ok(serde_json::to_string_pretty(&info)?)
    }

    pub fn plugins(&self, build: &Build) -> Result<Plugins> {
        self.plugin_status(build).map(|(_, plugins)| plugins)
    }

    pub fn plugin_status(&self, build: &Build) -> Result<(Option<String>, Plugins)> {
        let data = self.agent(build, ["plugin", "status"])?;
        let reply: PluginReply =
            serde_json::from_slice(&data).context("Agent 未返回有效的插件状态")?;
        let mut plugins = BTreeMap::new();
        for plugin in reply.plugins {
            ensure!(
                state::valid_digest(&plugin.digest),
                "Agent 插件摘要格式错误"
            );
            ensure!(
                plugins.insert(plugin.plugin_id.clone(), plugin).is_none(),
                "Agent 返回重复插件 ID"
            );
        }
        Ok((reply.boot_id, plugins))
    }

    pub fn need_record(&self) -> Result<Record> {
        self.files
            .record()?
            .context("尚无已提交的 Agent 安装；请从离线包安装或清理残留")
    }

    fn lock(&self) -> Result<crate::platform::InstallationLock> {
        let lock = crate::platform::installation_lock()?;
        ensure!(
            crate::platform::discover()?.as_ref() == Some(&self.service),
            "安装登记已变化；请重新打开入口"
        );
        Ok(lock)
    }

    pub(crate) fn no_pending(&self) -> Result<()> {
        ensure!(
            self.files.transaction()?.is_none()
                && !crate::package_updater::has_pending(&self.service)?,
            "上次更新未收尾；请先执行恢复"
        );
        Ok(())
    }

    pub fn start(&self, restart: bool) -> Result<Health> {
        let _lock = self.lock()?;
        self.no_pending()?;
        let record = self.need_record()?;
        self.files.verify_build(AGENT, &record.agent)?;
        if restart {
            self.stop_checked()?;
        }
        let health = self.start_locked(&record)?;
        crate::platform::autostart(Target::Agent, true)
            .context("Agent 已就绪，但开机自启未确认；请核对权限后重试启动")?;
        Ok(health)
    }

    pub(super) fn start_locked(&self, record: &Record) -> Result<Health> {
        if matches!(self.service.status()?, Status::Missing) {
            self.service.register()?;
        }
        let status = self.service.status()?;
        ensure!(
            !matches!(status, Status::Starting | Status::Stopping),
            "Agent 正在切换运行状态；稍后重试"
        );
        let was_running = running(&status);
        let before = self.plugins(&record.agent)?;
        for plugin in before
            .values()
            .filter(|plugin| plugin.enabled && !plugin.uninstall_pending)
        {
            self.service.prepare_plugin_owner(&plugin.plugin_id, true)?;
        }
        #[cfg(target_os = "linux")]
        {
            self.service.resume_pty()?;
            self.file_executor_running(true)?;
        }
        let starting = if was_running {
            Ok(())
        } else {
            self.service.start()
        };
        let outcome = starting
            .and_then(|()| self.wait_ready(&record.agent))
            .and_then(|health| {
                check_plugins(
                    &before,
                    &self.plugins(&record.agent)?,
                    &BTreeMap::new(),
                    true,
                    false,
                    false,
                )?;
                Ok(health)
            });
        match outcome {
            Err(error) if !was_running => match self.service.stop() {
                Ok(()) => Err(error).context("启动未通过检查，已停止候选进程"),
                Err(stop) => {
                    Err(error).context(format!("启动未通过检查，且停止候选失败：{stop:#}"))
                }
            },
            result => result,
        }
    }

    pub fn stop_all(&self) -> Result<()> {
        let _lock = self.lock()?;
        self.no_pending()?;
        let record = self.need_record()?;
        // 先查活动 Runner，避免关闭管理入口后用户无法正常结束实例或会话。
        let state = self.service.state();
        let check_owners = state::directory(&state.join("plugin-owners"))?
            || state::directory(&state.join("terminal-pty"))?
            || state::directory(&state.join("process-native"))?;
        if check_owners {
            self.stop_owners(&record.agent, true)?;
        }
        self.stop_checked()?;
        crate::platform::autostart(Target::Agent, false)
            .context("Agent 已停止，但开机自启撤销未确认；请核对权限后重试停止")?;
        if check_owners {
            self.stop_owners(&record.agent, false)?;
        }
        #[cfg(target_os = "linux")]
        {
            self.service.pause_runners()?;
            self.file_executor_running(false)?;
        }
        if let Some(client) = record.client {
            self.files.verify_build(CLIENT, &client)?;
            self.service.stop_clients(&self.files.binary(CLIENT))?;
        }
        Ok(())
    }

    fn stop_owners(&self, agent: &Build, check: bool) -> Result<()> {
        let mut args = vec![
            "plugin",
            "stop-owners",
            "--id",
            "terminal.pty",
            "--id",
            "process.native",
        ];
        if check {
            args.push("--check");
        }
        let reply: serde_json::Value = serde_json::from_slice(&self.agent(agent, args)?)?;
        ensure!(
            reply["checked"] == true && reply["stopped"] == !check,
            "未收到独立 Runner 的有效确认"
        );
        Ok(())
    }

    #[cfg(target_os = "linux")]
    fn file_executor_running(&self, running: bool) -> Result<()> {
        let state = self.service.state();
        if state::regular(&state.join("node-identity.json"))? {
            let node = file_manager::node(&state)?;
            file_manager::set_running(&node, file_manager::service_peer()?, running)?;
        }
        Ok(())
    }

    pub(super) fn stop_checked(&self) -> Result<()> {
        if !matches!(self.service.status()?, Status::Missing | Status::Stopped) {
            self.service.stop()?;
        }
        ensure!(
            matches!(
                self.service.status()?,
                Status::Missing | Status::Stopped | Status::Failed(_)
            ),
            "系统未确认 Agent 已停止"
        );
        Ok(())
    }

    pub fn set_enabled(&self, id: &str, enabled: bool) -> Result<Plugin> {
        let _lock = self.lock()?;
        self.no_pending()?;
        let record = self.need_record()?;
        let was_running = running(&self.service.status()?);
        let before = was_running
            .then(|| self.health(&record.agent))
            .transpose()?;
        if enabled {
            ensure!(
                self.plugins(&record.agent)?.contains_key(id),
                "未找到所选的插件"
            );
            self.service.prepare_plugin_owner(id, true)?;
            #[cfg(target_os = "linux")]
            if id == FILE_PLUGIN {
                let node = file_manager::node(&self.service.state())?;
                ensure!(
                    file_manager::root(&node)?.is_some(),
                    "请先从菜单 9 设置文件管理授权"
                );
            }
        }
        let action = if enabled { "enable" } else { "disable" };
        self.agent(&record.agent, ["plugin", action, "--id", id])?;
        let current = self
            .plugins(&record.agent)?
            .remove(id)
            .context("操作后找不到插件记录")?;
        ensure!(current.enabled == enabled, "实际启用意图与请求不一致");
        if let Some(before) = before {
            ensure!(
                self.health(&record.agent)?.boot_id == before.boot_id,
                "操作中 Agent 已重启，请刷新状态"
            );
        } else {
            ensure!(
                !running(&self.service.status()?),
                "操作后 Agent 意外变为运行状态"
            );
        }
        if enabled && was_running {
            ensure!(
                current.ready && current.generation.is_some(),
                "插件尚未就绪：{}",
                current.problem.as_deref().unwrap_or("未返回原因")
            );
        } else if !enabled {
            ensure!(
                !current.ready
                    && current.generation.is_none()
                    && current.worker_generation.is_none()
                    && current.stopping_generations.is_empty(),
                "禁用意图已保存，但仍未确认 Worker 已停止：{}",
                current
                    .problem
                    .as_deref()
                    .unwrap_or("请刷新实际代次后重试或明确强停")
            );
        }
        Ok(current)
    }

    pub fn force_stop(&self, id: &str, generation: u64, boot_id: &str) -> Result<()> {
        // 不争抢普通操作锁：强停须能中断另一个请求的排空等待。Agent 用启动标识和代次核对所有权。
        ensure!(
            crate::platform::discover()?.as_ref() == Some(&self.service),
            "安装登记已变化；请重新打开入口"
        );
        let record = self.need_record()?;
        let generation_arg = generation.to_string();
        self.agent(
            &record.agent,
            [
                "plugin",
                "force-stop",
                "--id",
                id,
                "--generation",
                &generation_arg,
                "--boot-id",
                boot_id,
            ],
        )?;
        let (current_boot, after) = self.plugin_status(&record.agent)?;
        ensure!(
            current_boot.as_deref() == Some(boot_id),
            "操作后 Agent 启动标识变化；请刷新实际状态"
        );
        ensure!(
            after
                .get(id)
                .is_none_or(|p| p.worker_generation.or(p.generation) != Some(generation)
                    && !p.stopping_generations.contains(&generation)),
            "尚未确认指定 Worker 已退出"
        );
        Ok(())
    }

    pub fn reload_or_remove(&self, id: &str, reload: bool) -> Result<()> {
        let _lock = self.lock()?;
        if !reload {
            policy::require_plugin_mode(&self.service.state())?;
        }
        self.no_pending()?;
        let record = self.need_record()?;
        let before = self.plugins(&record.agent)?;
        let selected = before.get(id).context("未找到所选的插件")?;
        let health = if running(&self.service.status()?) {
            Some(self.health(&record.agent)?)
        } else {
            None
        };
        if reload {
            ensure!(health.is_some(), "Agent 未运行；启动后再重载插件");
            ensure!(
                selected.enabled && !selected.uninstall_pending,
                "只可重载已启用且未待卸载的插件"
            );
            self.service.prepare_plugin_owner(id, true)?;
        }
        self.agent(
            &record.agent,
            [
                "plugin",
                if reload { "reload" } else { "uninstall" },
                "--id",
                id,
            ],
        )?;
        let after = self.plugins(&record.agent)?;
        if reload {
            let found = after.get(id).context("重载后插件不在活动表")?;
            check_reloaded(selected, found)?;
        } else {
            ensure!(!after.contains_key(id), "卸载后插件仍在安装表");
            #[cfg(target_os = "linux")]
            if id == FILE_PLUGIN {
                file_manager::uninstall(&file_manager::node(&self.service.state())?)?;
            }
            self.service
                .remove_plugin_owner(id)
                .context("插件已卸载，但独立 Runner 登记未清理；可从全部卸载流程收尾")?;
        }
        for (other, old) in before.iter().filter(|(other, _)| other.as_str() != id) {
            let found = after.get(other).context("无关插件已消失")?;
            ensure!(
                found.digest == old.digest && found.generation == old.generation,
                "无关插件 {other} 发生变化"
            );
        }
        if let Some(health) = health {
            ensure!(
                self.health(&record.agent)?.boot_id == health.boot_id,
                "Agent 在插件操作期间重启了"
            );
        }
        Ok(())
    }

    #[cfg(target_os = "linux")]
    pub fn file_root(&self) -> Result<Option<PathBuf>> {
        file_manager::root(&file_manager::node(&self.service.state())?)
    }

    #[cfg(target_os = "linux")]
    pub fn configure_files(&self, root: Option<&Path>) -> Result<()> {
        let _lock = self.lock()?;
        self.no_pending()?;
        let record = self.need_record()?;
        let plugin = self.plugins(&record.agent)?.remove(FILE_PLUGIN);
        ensure!(
            root.is_none() || plugin.is_some(),
            "请先从发行包选装文件管理插件"
        );
        let node = file_manager::node(&self.service.state())?;
        let previous = file_manager::root(&node)?;
        let peer = file_manager::service_peer()?;
        let canonical = root
            .map(|path| file_manager::root_dir(path, self.service.root()))
            .transpose()?;
        let root = canonical.as_deref();
        let quiesce = plugin.is_some_and(|plugin| plugin.enabled) && root != previous.as_deref();
        if quiesce {
            self.agent(&record.agent, ["plugin", "disable", "--id", FILE_PLUGIN])?;
            let plugin = self
                .plugins(&record.agent)?
                .remove(FILE_PLUGIN)
                .context("文件插件消失")?;
            ensure!(
                !plugin.enabled
                    && plugin.worker_generation.is_none()
                    && plugin.stopping_generations.is_empty(),
                "旧文件 Worker 尚未排空，未修改授权"
            );
        }
        let result = file_manager::configure(&node, root, peer, self.service.root());
        if quiesce
            && (root.is_some() && result.is_ok()
                || result.is_err() && previous.is_some() && file_manager::root(&node)?.is_some())
        {
            self.agent(&record.agent, ["plugin", "enable", "--id", FILE_PLUGIN])
                .context("授权处理完成，但插件未能恢复启用")?;
        }
        result
    }

    #[cfg(target_os = "linux")]
    pub fn repair_file_traversal(&self) -> Result<()> {
        let _lock = self.lock()?;
        self.no_pending()?;
        self.need_record()?;
        file_manager::repair(
            &file_manager::node(&self.service.state())?,
            file_manager::service_peer()?,
            self.service.root(),
        )
    }

    #[cfg(target_os = "linux")]
    pub fn update_file_executor(&self, package: &crate::archive::Package) -> Result<()> {
        let _lock = self.lock()?;
        policy::require_plugin_mode(&self.service.state())?;
        self.no_pending()?;
        self.need_record()?;
        let verified = crate::archive::Package::open_verified_for(
            package.path(),
            std::env::consts::OS,
            std::env::consts::ARCH,
            &[build_public_key()?],
        )?;
        ensure!(
            verified.fingerprint() == package.fingerprint(),
            "文件执行器原包在确认后改变"
        );
        verified.verify_payloads()?;
        let package = verified;
        let component = package
            .manifest()
            .components
            .iter()
            .find(|c| c.id == file_manager::EXECUTOR)
            .context("发行包未包含 Linux 文件执行器")?;
        let payload = component.files.first().context("文件执行器没有有效载荷")?;
        let stage = package.stage(&[file_manager::EXECUTOR])?;
        let node = file_manager::node(&self.service.state())?;
        file_manager::update_bound_executor(
            &node,
            file_manager::service_peer()?,
            &stage.path().join(&component.path),
            &payload.sha256,
        )
    }

    #[cfg(target_os = "linux")]
    pub fn native_delegation_plan(&self) -> Result<crate::platform::NativeDelegationPlan> {
        let record = self.need_record()?;
        let plugins = self.plugins(&record.agent)?;
        let enabled = plugins
            .get("process.native")
            .is_some_and(|plugin| plugin.enabled && !plugin.uninstall_pending);
        self.service.plan_native_delegation(enabled)
    }

    #[cfg(target_os = "linux")]
    pub fn update_native_delegation(
        &self,
        approved: crate::platform::NativeDelegationPlan,
    ) -> Result<crate::platform::NativeDelegationStatus> {
        let _lock = self.lock()?;
        self.no_pending()?;
        let plan = self.native_delegation_plan()?;
        ensure!(plan == approved, "Runner 资源委派计划已变化，请重新确认");
        self.service.configure_native_delegation(plan)
    }

    #[cfg(target_os = "linux")]
    pub fn maintain_docker(&self, online: &crate::platform::docker::Online) -> Result<()> {
        let _lock = self.lock()?;
        self.no_pending()?;
        self.need_record()?;
        online.execute()?;
        let access = (|| -> Result<bool> {
            let plan = self.service.plan_runtime(true)?;
            Ok(plan.grants_docker()
                && self.service.resync_runtime()?
                && running(&self.service.status()?)
                && self.service.check_runtime(plan, true)?)
        })();
        match access {
            Ok(true) => {
                println!("已核对 Engine、加速器及运行中 Agent 的 Docker 附加组，请刷新节点探测。")
            }
            _ => println!(
                "Engine 和加速器已核验；未确认运行中 Agent 的访问授权。请从 Docker 运行环境授权并检查插件启用状态，不要重复安装。"
            ),
        }
        Ok(())
    }

    #[cfg(target_os = "linux")]
    pub fn runtime_plan(&self, grant: bool) -> Result<crate::platform::RuntimePlan> {
        let record = self.need_record()?;
        if grant {
            let plugins = self.plugins(&record.agent)?;
            ensure!(
                plugins
                    .get(DOCKER_PLUGIN)
                    .is_some_and(|p| !p.uninstall_pending),
                "请先安装 Docker 实例插件，再授权并启用"
            );
        }
        let plan = self.service.plan_runtime(grant)?;
        ensure!(!grant || plan.grants_docker(), "{}", plan.note);
        Ok(plan)
    }

    #[cfg(target_os = "linux")]
    pub fn update_runtime(&self, approved: crate::platform::RuntimePlan) -> Result<()> {
        let _lock = self.lock()?;
        self.no_pending()?;
        let record = self.need_record()?;
        let plan = self.runtime_plan(approved.grants_docker())?;
        ensure!(plan == approved, "运行环境计划已变化，请重新确认");
        let previous = self.service.resync_runtime()?;
        let status = self.service.status()?;
        ensure!(
            !matches!(status, Status::Starting | Status::Stopping),
            "Agent 正在切换运行状态；稍后重试"
        );
        let grant = plan.grants_docker();
        let was_running = running(&status);
        let credentials_match = !was_running || self.service.check_runtime(plan, grant)?;
        if previous == grant && credentials_match {
            println!("运行环境无变化，未重启 Agent。");
            return Ok(());
        }
        let health = was_running
            .then(|| self.health(&record.agent))
            .transpose()?;
        if was_running {
            self.stop_checked()?;
        }
        let outcome = (|| -> Result<()> {
            self.service.configure_runtime(grant)?;
            if let Some(old) = &health {
                self.service.start()?;
                let new = self.wait_ready(&record.agent)?;
                ensure!(
                    new.node_id == old.node_id && new.boot_id != old.boot_id,
                    "环境更新后的节点身份或启动标识不正确"
                );
                ensure!(
                    self.service.check_runtime(plan, grant)?,
                    "新进程的 Docker 组权限与计划不符"
                );
            }
            Ok(())
        })();
        if let Err(error) = outcome {
            let rollback = (|| -> Result<()> {
                self.service.resync_runtime()?;
                self.stop_checked()?;
                self.service.configure_runtime(previous)?;
                if let Some(old) = &health {
                    self.service.start()?;
                    ensure!(
                        self.wait_ready(&record.agent)?.node_id == old.node_id,
                        "环境回退后的节点身份不正确"
                    );
                    ensure!(
                        self.service.check_runtime(plan, previous)?,
                        "回退后的 Docker 组权限不符"
                    );
                }
                Ok(())
            })();
            return match rollback {
                Ok(()) => Err(error).context("运行环境未更新，已恢复原服务配置和运行状态"),
                Err(rollback) => {
                    Err(error).context(format!("运行环境更新失败，恢复未完成：{rollback:#}"))
                }
            };
        }
        if was_running {
            println!("已更新运行环境并验证 Agent 仍使用原节点身份；未重启 Docker Engine。");
        } else {
            println!("已更新运行环境；Agent 保持停止，下次启动时应用权限。");
        }
        Ok(())
    }

    /// 本机菜单持有安装锁，并保留授权、摘要与组件来源相同的归档快照。
    pub fn apply_staged_locked(
        &self,
        package: &PinnedPackage,
        signature: &SignatureStatus,
        staged: &Staged,
        ids: &BTreeSet<String>,
        host: &HostOptions,
        deployment: Options,
        unsigned_generation: Option<&str>,
    ) -> Result<()> {
        self.apply_inner(
            package,
            signature,
            |_| Ok(staged),
            ids,
            (host, deployment, unsigned_generation),
            None,
        )?;
        if ids.contains(AGENT) {
            crate::platform::sync_boot_after_install(
                Target::Agent,
                running(&self.service.status()?),
            );
        }
        Ok(())
    }

    pub(super) fn apply_agent_update_locked(
        &self,
        package: &VerifiedPackage,
        request: &UpdateRequest,
        node_id: &str,
    ) -> Result<()> {
        request.validate()?;
        ensure!(
            package.fingerprint() == request.archive_sha256,
            "独立更新的原包摘要已改变"
        );
        self.apply_inner(
            package,
            &SignatureStatus::Verified(package.key_id().to_owned()),
            |ids| package.stage(ids),
            &BTreeSet::from([AGENT.into()]),
            (&HostOptions::default(), Options::default(), None),
            Some((request, node_id)),
        )
    }

    fn apply_inner<S: std::borrow::Borrow<Staged>>(
        &self,
        package: &PinnedPackage,
        signature: &SignatureStatus,
        stage_package: impl FnOnce(&[&str]) -> Result<S>,
        ids: &BTreeSet<String>,
        options: (&HostOptions, Options, Option<&str>),
        remote: Option<(&UpdateRequest, &str)>,
    ) -> Result<()> {
        let (host, deployment, unsigned_generation) = options;
        let enable_docker = host.enable_docker;
        let file_root = host.file_root();
        let lock_agent = deployment.unsigned && ids.contains(AGENT);
        let activate_standard = deployment.standard && ids.contains(AGENT);
        let manifest = package.manifest();
        let already_standard = plugin_policy::standard(Target::Agent, self.service.root())?;
        ensure!(
            remote.is_none() || !already_standard,
            "{}",
            policy::OFFLINE_UPDATE_REQUIRED
        );
        let complete = plugin_policy::require_complete(
            Target::Agent,
            self.service.root(),
            activate_standard,
            ids.contains(AGENT),
            signature,
        )?;
        PluginPolicy::read(self.service.root())?;
        let authorize = || -> Result<()> {
            let now = check_signing(package, signature, ids, self.service.root(), lock_agent)?;
            ensure!(
                now.as_deref() == unsigned_generation,
                "本机未签名例外已改变；请重新选择归档"
            );
            Ok(())
        };
        authorize()?;
        let registered = crate::platform::discover()?;
        if let Some(service) = &registered {
            ensure!(
                service == &self.service,
                "安装登记与当前目标不匹配；请重新打开入口"
            );
        } else {
            self.ensure_unclaimed()?;
        }
        let before_record = if registered.is_some() {
            self.files.record()?
        } else {
            None
        };
        ensure!(
            !enable_docker || (cfg!(target_os = "linux") && ids.contains(DOCKER_PLUGIN)),
            "仅 Linux 可启用所选 Docker 插件"
        );
        ensure!(
            manifest.os == std::env::consts::OS && manifest.arch == std::env::consts::ARCH,
            "离线包目标与当前平台不匹配"
        );
        let mut chosen = select(manifest, ids)?;
        ensure!(!chosen.is_empty(), "没有选择组件");
        validate_dependencies(&chosen, before_record.as_ref())?;
        // 原始包首先校验并解到归档适配器的私有暂存，不触碰安装。
        ensure!(
            file_root.is_none()
                || (cfg!(target_os = "linux")
                    && before_record.is_none()
                    && ids.contains(FILE_PLUGIN)),
            "仅 Linux 首装所选文件插件时可同时授权目录"
        );
        let mut id_list: Vec<&str> = chosen
            .iter()
            .map(|component| component.id.as_str())
            .collect();
        #[cfg(target_os = "linux")]
        let executor = if ids.contains(FILE_PLUGIN) {
            let component = manifest
                .components
                .iter()
                .find(|c| c.id == file_manager::EXECUTOR)
                .context("Linux 文件管理包缺少可信执行器载荷")?;
            id_list.push(file_manager::EXECUTOR);
            Some(component)
        } else {
            None
        };
        #[cfg(not(target_os = "linux"))]
        let _ = &mut id_list;
        let raw = stage_package(&id_list).context("选定载荷未通过校验，未应用更新")?;
        let raw = raw.borrow();
        authorize()?;
        if remote.is_none() {
            self.no_pending()?;
            self.service.prepare_root()?;
        } else {
            ensure!(
                self.files.transaction()?.is_none(),
                "已有不属于本次远程更新的安装事务"
            );
        }
        if let Some(old) = before_record.as_ref() {
            if !state::regular(&self.files.binary(AGENT))? {
                ensure!(remote.is_none(), "远程更新不能修复缺失的原 Agent");
                ensure!(
                    !activate_standard || already_standard,
                    "原 Agent 程序缺失。请先用同摘要的原归档修复，随后从「更新运行环境」启用标准部署"
                );
                if complete {
                    let core = chosen
                        .iter()
                        .copied()
                        .find(|c| c.id == AGENT)
                        .context("未选择兼容 Agent 本体")?;
                    self.preflight(raw.path(), Some(core), &old.agent, None, &[], true)?;
                }
                return self.repair_binary(old, &chosen, raw.path(), AGENT);
            }
            if old.client.is_some()
                && !state::regular(&self.files.binary(CLIENT))?
                && ids.contains(CLIENT)
            {
                if complete {
                    let core = chosen
                        .iter()
                        .copied()
                        .find(|c| c.id == AGENT)
                        .context("未选择兼容 Agent 本体")?;
                    ensure!(
                        component_build(core)? == old.agent && chosen.len() == 2,
                        "请勾选已装同构建的 Agent 本体和原调试客户端；不得同时切换其他组件"
                    );
                    self.files.verify_build(AGENT, &old.agent)?;
                    self.verify_standard_agent(&self.files.binary(AGENT))?;
                    chosen.retain(|c| c.id == CLIENT);
                    self.repair_binary(old, &chosen, raw.path(), CLIENT)?;
                    if activate_standard {
                        self.mark_standard_for(&old.agent)?;
                    }
                    return Ok(());
                }
                return self.repair_binary(old, &chosen, raw.path(), CLIENT);
            }
        }
        let (old, before) = self.overview()?;
        ensure!(before_record == old, "安装在读取包期间变化，请重开选择菜单");
        let manifests = chosen
            .iter()
            .filter(|c| c.kind == "plugin")
            .map(|c| Ok((c.id.clone(), package.plugin_manifest(&c.id)?)))
            .collect::<Result<BTreeMap<_, _>>>()?;
        let enabled = validate_plugin_dependencies(
            manifests.values(),
            &before,
            enable_docker,
            file_root.is_some(),
        )?;
        let status = self.service.status()?;
        ensure!(
            !matches!(status, Status::Starting | Status::Stopping),
            "Agent 正在切换运行状态；稍后重试"
        );
        let was_running = running(&status);
        ensure!(
            old.is_some() || !was_running,
            "已发现运行中的 Agent，但没有完整的安装记录"
        );
        if !was_running {
            self.ensure_no_foreign_agent()?;
        }
        let before_health = if was_running {
            Some(self.health(&old.as_ref().context("缺少原构建")?.agent)?)
        } else {
            None
        };
        if let Some((request, node_id)) = remote {
            let health = before_health
                .as_ref()
                .context("远程更新需要原 Agent 正在运行")?;
            ensure!(
                health.boot_id == request.expected_boot_id
                    && health.build_id == request.expected_agent_sha256
                    && health.node_id == node_id,
                "运行中的原 Agent 已变化，未应用远程更新"
            );
        }
        chosen.retain(|c| {
            installed_build(old.as_ref(), &before, &c.id)
                .is_none_or(|old| Some(old) != component_build(c).ok())
        });
        #[cfg(target_os = "linux")]
        let executor_switch =
            if let Some(component) = executor.filter(|_| complete && old.is_some()) {
                let node = file_manager::node(&self.service.state())?;
                file_manager::plan_offline_executor(
                    &node,
                    file_manager::service_peer()?,
                    &component.files[0].sha256,
                )?
            } else {
                None
            };
        #[cfg(windows)]
        let executor_switch = None;
        if chosen.is_empty() && executor_switch.is_none() {
            if complete {
                let build = &old.as_ref().context("缺少已装 Agent 记录")?.agent;
                if activate_standard {
                    self.mark_standard_for(build)?;
                } else {
                    self.files.verify_build(AGENT, build)?;
                    self.verify_standard_agent(&self.files.binary(AGENT))?;
                }
            }
            if lock_agent {
                self.verify_signing_agent(&self.files.binary(AGENT))?;
                crate::plugin_policy::lock(
                    crate::plugin_policy::Target::Agent,
                    self.service.root(),
                )?;
            }
            println!("所选组件的程序和数据均无变化。");
            return Ok(());
        }
        #[cfg(target_os = "linux")]
        let executor = executor
            .filter(|_| executor_switch.is_some() || chosen.iter().any(|c| c.id == FILE_PLUGIN));
        #[cfg(target_os = "linux")]
        let retain_file_executor = if let Some(component) =
            executor.filter(|_| old.is_some() && executor_switch.is_none())
        {
            let node = file_manager::node(&self.service.state())?;
            file_manager::retain_active_executor(
                &node,
                &component.version,
                &component.files[0].sha256,
                file_manager::service_peer()?,
            )?
        } else {
            false
        };
        let agent = chosen
            .iter()
            .find(|c| c.id == AGENT)
            .map(|c| component_build(c))
            .transpose()?;
        let client = chosen
            .iter()
            .find(|c| c.id == CLIENT)
            .map(|c| component_build(c))
            .transpose()?;
        let plugins: Vec<&Component> = chosen
            .iter()
            .copied()
            .filter(|c| c.kind == "plugin")
            .collect();
        let targets = plugins
            .iter()
            .map(|c| Ok((c.id.clone(), (component_build(c)?, enabled[&c.id]))))
            .collect::<Result<BTreeMap<_, _>>>()?;
        ensure!(plugins.len() <= 64, "一次最多选择 64 个插件；可分批处理");
        let next = Record {
            format: 1,
            revision: old
                .as_ref()
                .map_or(Some(1), |record| record.revision.checked_add(1))
                .context("安装记录序号已用尽")?,
            agent: agent
                .clone()
                .or_else(|| old.as_ref().map(|record| record.agent.clone()))
                .context("首次安装须选中 Agent")?,
            client: client
                .clone()
                .or_else(|| old.as_ref().and_then(|record| record.client.clone())),
        };
        let plugin_archive = (!plugins.is_empty())
            .then(|| self.archive_for_agent(package))
            .transpose()?;
        if complete || agent.is_some() || !plugins.is_empty() {
            let candidate = chosen.iter().copied().find(|c| c.id == AGENT);
            self.preflight(
                raw.path(),
                candidate,
                &next.agent,
                plugin_archive
                    .as_ref()
                    .map(|file| (file.path(), package.fingerprint(), unsigned_generation)),
                &plugins,
                complete,
            )
            .context("选定方案预检失败；未停止或切换现有 Agent")?;
        }
        for (id, modified, old_build) in [
            (AGENT, agent.is_some(), old.as_ref().map(|r| &r.agent)),
            (
                CLIENT,
                client.is_some(),
                old.as_ref().and_then(|r| r.client.as_ref()),
            ),
        ] {
            if modified {
                if let Some(build) = old_build {
                    self.files.verify_build(id, build)?;
                } else {
                    ensure!(
                        !state::regular(&self.files.binary(id))?,
                        "已有同名非本安装文件：{}",
                        self.files.binary(id).display()
                    );
                }
            }
            ensure!(
                !state::regular(&self.files.backup(id))?,
                "发现不明构建备份：{}",
                self.files.backup(id).display()
            );
        }
        if executor_switch.is_some() {
            ensure!(
                !state::regular(&self.files.backup("gsm-file-executor"))?,
                "发现没有对应事务的文件执行器备份"
            );
        }
        ensure!(
            !state::regular(&self.files.control.join(policy::SETUP_SNAPSHOT))?,
            "发现没有对应事务的标准部署快照，请先核查处理"
        );
        ensure!(
            !state::regular(&self.files.snapshot())?,
            "发现不明插件快照，不会覆盖：{}",
            self.files.snapshot().display()
        );
        ensure!(
            !state::directory(&self.files.staging())?,
            "存在不明暂存目录，不会覆盖：{}",
            self.files.staging().display()
        );
        if let Some((request, node_id)) = remote {
            let original = self.health(&old.as_ref().context("远程更新须有已安装记录")?.agent)?;
            ensure!(
                original.boot_id == request.expected_boot_id && original.node_id == node_id,
                "预检后原 Agent 已变化，未开始切换"
            );
        }
        authorize()?;
        if lock_agent {
            crate::plugin_policy::lock(crate::plugin_policy::Target::Agent, self.service.root())?;
        }
        if already_standard && let Some(old) = old.as_ref() {
            self.files.verify_build(AGENT, &old.agent)?;
            self.verify_standard_agent(&self.files.binary(AGENT))?;
        }
        let stop_for_offline_plugins =
            complete && !plugins.is_empty() && agent.is_none() && was_running;
        let mut tx = Transaction {
            old,
            next,
            agent_change: agent.is_some(),
            client_change: client.is_some(),
            plugin_change: !plugins.is_empty(),
            new_plugins: targets
                .keys()
                .filter(|id| !before.contains_key(*id))
                .cloned()
                .collect(),
            applying: false,
            was_running,
            node_id: before_health.as_ref().map(|h| h.node_id.clone()),
            offline_selection: (complete && !plugins.is_empty()).then(|| OfflineSelection {
                archive_sha256: package.fingerprint().to_owned(),
                plugin_ids: plugins
                    .iter()
                    .map(|component| component.id.clone())
                    .collect(),
            }),
            stop_for_offline_plugins,
            activate_standard: activate_standard && !already_standard,
            guarded_switch_started: complete.then_some(false),
            executor_switch,
        };
        self.files.journal(&tx)?;
        #[cfg(target_os = "linux")]
        let mut first_file_node = None;
        let result = (|| -> Result<()> {
            self.backup(&tx)?;
            if tx.activate_standard {
                let _payload = policy::try_payload_lock(&self.service.state())?;
                ensure!(
                    !crate::package_updater::has_pending(&self.service)?,
                    "已有新交接，请先按原任务对账，未开始标准覆盖"
                );
                policy::set_standard_pending(self.service.root())?;
            }
            tx.applying = true;
            self.files.journal(&tx)?;
            let restarting = (tx.agent_change || tx.stop_for_offline_plugins) && tx.was_running;
            if restarting {
                self.stop_checked().context("无法停止旧 Agent")?;
            }
            if tx.offline_selection.is_some()
                && let Some(old) = &tx.old
            {
                // 停止前允许启停；恢复以真正停止后的快照为准，不能把同时保存的选择回退掉。
                self.backup_offline_plugins(&old.agent)?;
                check_plugins(
                    &before,
                    &self.plugins(&old.agent)?,
                    &BTreeMap::new(),
                    false,
                    false,
                    false,
                )
                .context("停止前插件选择发生变化；已保护实际选择，请重新确认覆盖")?;
            }
            if tx.guarded_switch_started.is_some() {
                tx.guarded_switch_started = Some(true);
                self.files.journal(&tx)?;
            }
            for (id, build) in [(AGENT, agent.as_ref()), (CLIENT, client.as_ref())] {
                if let Some(build) = build {
                    let component = chosen
                        .iter()
                        .find(|c| c.id == id)
                        .context("构建不在候选清单")?;
                    let replace = tx
                        .old
                        .as_ref()
                        .is_some_and(|old| id == AGENT || old.client.is_some());
                    state::publish_binary(
                        &raw.path().join(&component.path),
                        &self.files.binary(id),
                        &build.digest,
                        replace,
                    )?;
                }
            }
            if let Some(archive) = &plugin_archive {
                authorize()?;
                for component in &plugins {
                    self.service
                        .prepare_plugin_owner(&component.id, targets[&component.id].1)?;
                }
                if tx.offline_selection.is_some() {
                    self.setup_payload(
                        &tx.next.agent,
                        SetupPayload::Apply {
                            archive: archive.path().to_owned(),
                        },
                    )?;
                } else {
                    self.agent(
                        &tx.next.agent,
                        archive_args(
                            "apply",
                            archive.path(),
                            package.fingerprint(),
                            unsigned_generation,
                            plugins.iter().map(|c| c.id.as_str()),
                        ),
                    )
                    .context("未能从原归档应用选定的插件")?;
                }
                for (id, (_, enabled)) in &targets {
                    if !before.contains_key(id)
                        && !(cfg!(target_os = "linux") && id == FILE_PLUGIN)
                        && *enabled != manifests[id].default_enabled.unwrap_or(true)
                    {
                        let action = if *enabled { "enable" } else { "disable" };
                        self.agent(&tx.next.agent, ["plugin", action, "--id", id])?;
                    }
                }
            }
            if matches!(self.service.status()?, Status::Missing) {
                ensure!(
                    remote.is_none(),
                    "保留的 Agent 登记已消失，远程更新不会新建服务"
                );
                self.service.register().context("无法登记 Agent 后台托管")?;
            }
            #[cfg(target_os = "linux")]
            let first_runtime = if tx.old.is_none() && enable_docker {
                host.check(&self.service)?;
                let plan = self.service.plan_runtime(true)?;
                ensure!(
                    host.docker_plan == Some(plan),
                    "默认 Docker 组已变化，请重新核对后重试"
                );
                println!("{}", plan.note);
                self.service.configure_runtime(plan.grants_docker())?;
                Some(plan)
            } else {
                None
            };
            let should_run = tx.old.is_none() || tx.was_running;
            if tx.agent_change && remote.is_none() && !activate_standard {
                crate::package_updater::deploy(&self.service)
                    .context("未能部署同批强制验签的远程更新执行器")?;
            }
            if tx.old.is_none() || restarting {
                self.service.start().context("无法启动候选 Agent")?;
            }
            #[cfg(target_os = "linux")]
            if let Some(component) = executor.filter(|_| !retain_file_executor) {
                if tx.old.is_none() {
                    self.wait_ready(&tx.next.agent)?;
                }
                let node = file_manager::node(&self.service.state())?;
                if tx.old.is_none() {
                    first_file_node = Some(node.clone());
                }
                let digest = &component.files[0].sha256;
                let source = raw.path().join(&component.path);
                if let Some(switch) = &tx.executor_switch {
                    ensure!(
                        switch.node == node && switch.candidate == *digest,
                        "候选文件执行器与事务或节点身份不一致"
                    );
                    file_manager::switch_offline_executor(
                        switch,
                        file_manager::service_peer()?,
                        &source,
                        false,
                    )?;
                } else {
                    file_manager::publish_executor(&node, &source, digest)?;
                }
                if let Some(approval) = &host.files {
                    approval.apply(&node, file_manager::service_peer()?, self.service.root())?;
                    self.agent(&tx.next.agent, ["plugin", "enable", "--id", FILE_PLUGIN])?;
                }
            }
            if should_run {
                let health = self.wait_ready(&tx.next.agent)?;
                #[cfg(target_os = "linux")]
                if let Some(plan) = first_runtime.filter(|p| p.grants_docker()) {
                    ensure!(
                        self.service.plan_runtime(true)? == plan,
                        "首装期间 Docker 套接字或组权限发生变化"
                    );
                    if let Some(expected) = &host.engine {
                        ensure!(
                            &crate::platform::running_engine().map_err(|e| format!("{e:#}"))
                                == expected,
                            "Docker Engine 已改变或不再可用，无法确认就绪"
                        );
                    }
                    ensure!(
                        self.service.check_runtime(plan, true)?,
                        "首装服务进程未取得计划中的 Docker 组权限"
                    );
                }
                if let Some(before) = &before_health {
                    ensure!(health.node_id == before.node_id, "更新后节点身份改变");
                    ensure!(
                        (health.boot_id != before.boot_id) == restarting,
                        "实际启动标识与更新计划不一致"
                    );
                }
            } else {
                ensure!(
                    !running(&self.service.status()?),
                    "停止状态的 Agent 不应因更新自行运行"
                );
            }
            check_plugins(
                &before,
                &self.plugins(&tx.next.agent)?,
                &targets,
                should_run,
                should_run && !restarting,
                true,
            )?;
            self.files.save(&tx.next)?;
            Ok(())
        })();
        if let Err(error) = result {
            if remote.is_some() {
                // 远程更新执行器在同一把锁下对账并调用同一恢复函数；保留事务供它识别回退。
                return Err(error);
            }
            #[cfg(target_os = "linux")]
            let error = if let Some(node) = first_file_node {
                match file_manager::uninstall(&node) {
                    Ok(()) => error,
                    Err(cleanup) => error.context(format!("文件授权收尾失败：{cleanup:#}")),
                }
            } else {
                error
            };
            return match self.recover_locked() {
                Ok(()) => Err(error).context("未应用所选更新；已恢复操作前的安装状态"),
                Err(recovery) => Err(error).context(format!(
                    "恢复未完成：{recovery:#}。已保留恢复资料，重开入口后可重试恢复"
                )),
            };
        }
        self.finish_committed(&tx)
            .context("离线覆盖已提交，但部署策略或事务清理未确认；请在管理菜单恢复原事务")?;
        #[cfg(target_os = "linux")]
        if retain_file_executor {
            println!("保留已核验的现有文件执行器和原授权；未重启文件执行器。");
        }
        println!(
            "已校验并应用所选组件；Agent {}",
            status_text(&self.service.status()?)
        );
        Ok(())
    }

    fn repair_binary(
        &self,
        record: &Record,
        chosen: &[&Component],
        stage: &Path,
        id: &str,
    ) -> Result<()> {
        ensure!(
            chosen.len() == 1 && chosen[0].id == id,
            "已装的 {id} 程序缺失；请先只选择 {id} 修复"
        );
        let expected = if id == AGENT {
            &record.agent
        } else {
            record.client.as_ref().context("没有已装客户端记录")?
        };
        ensure!(
            &component_build(chosen[0])? == expected,
            "修复缺失的 {id} 需要与已装记录相同版本、相同摘要的原离线包"
        );
        if id == AGENT {
            ensure!(
                matches!(
                    self.service.status()?,
                    Status::Stopped | Status::Missing | Status::Failed(_)
                ),
                "运行状态未确认停止，不写入缺失程序"
            );
        }
        state::publish_binary(
            &stage.join(&chosen[0].path),
            &self.files.binary(id),
            &expected.digest,
            false,
        )?;
        println!("已按原安装摘要修复 {id} 程序；未修改节点身份、插件或后台状态。");
        Ok(())
    }

    pub(crate) fn ensure_unclaimed(&self) -> Result<()> {
        // 自选根允许带无关文件；只拒绝可能冒充受管状态的预置数据。
        if state::directory(&self.files.root)? {
            self.files.ensure_unclaimed_control()?;
            crate::package_updater::ensure_unclaimed(&self.service)?;
            let data = self.files.root.join("state");
            if state::directory(&data)? {
                for file in OWNED_STATE {
                    ensure!(
                        !state::regular(&data.join(file))?,
                        "未登记的安装位置已有节点数据，不会接管：{}",
                        data.join(file).display()
                    );
                }
                ensure!(
                    !state::regular(&self.files.snapshot())?
                        && !state::directory(&data.join("plugins"))?,
                    "未登记的安装位置已有插件数据，不会接管"
                );
                state::directory(&data.join("logs"))?;
            }
            if state::directory(&self.files.root.join("bin"))? {
                for id in [AGENT, CLIENT] {
                    ensure!(
                        !state::regular(&self.files.binary(id))?,
                        "未登记的安装位置已有同名文件，不会覆盖：{}",
                        self.files.binary(id).display()
                    );
                }
            }
        }
        Ok(())
    }

    fn backup_offline_plugins(&self, build: &Build) -> Result<()> {
        let bytes = self.agent(build, ["plugin", "snapshot", "-"])?;
        ensure!(bytes.len() <= 8 * 1024 * 1024, "插件快照超出恢复上限");
        let snapshot: serde_json::Value = serde_json::from_slice(&bytes)?;
        state::write_settings(&self.files.control.join(policy::SETUP_SNAPSHOT), &snapshot)
    }

    fn backup(&self, tx: &Transaction) -> Result<()> {
        #[cfg(target_os = "linux")]
        if let Some(switch) = &tx.executor_switch {
            file_manager::backup_bound_build(
                &switch.node,
                &self.files.backup("gsm-file-executor"),
                &switch.original,
            )?;
        }
        if let Some(old) = &tx.old {
            if tx.agent_change {
                state::publish_binary(
                    &self.files.binary(AGENT),
                    &self.files.backup(AGENT),
                    &old.agent.digest,
                    false,
                )?;
            }
            if let Some(client) = old.client.as_ref().filter(|_| tx.client_change) {
                state::publish_binary(
                    &self.files.binary(CLIENT),
                    &self.files.backup(CLIENT),
                    &client.digest,
                    false,
                )?;
            }
            if tx.plugin_change {
                if tx.offline_selection.is_some() {
                    self.backup_offline_plugins(&old.agent)?;
                } else {
                    self.agent(
                        &old.agent,
                        [
                            OsStr::new("plugin"),
                            OsStr::new("snapshot"),
                            self.files.snapshot().as_os_str(),
                        ],
                    )?;
                    ensure!(
                        state::regular(&self.files.snapshot())?,
                        "Agent 未落盘插件快照"
                    );
                }
            }
        }
        Ok(())
    }

    fn preflight(
        &self,
        original: &Path,
        framework: Option<&Component>,
        build: &Build,
        archive: Option<(&Path, &str, Option<&str>)>,
        plugins: &[&Component],
        standard: bool,
    ) -> Result<()> {
        let staged = tempfile::Builder::new()
            .prefix("preflight-")
            .tempdir_in(self.service.management())?;
        self.service.prepare_staging(staged.path())?;
        let executable = if let Some(framework) = framework {
            let candidate = staged.path().join(state::executable(AGENT));
            state::publish_binary(
                &original.join(&framework.path),
                &candidate,
                &build.digest,
                false,
            )?;
            candidate
        } else {
            self.files.verify_build(AGENT, build)?;
            self.files.binary(AGENT)
        };
        self.verify_signing_agent(&executable)?;
        if standard {
            self.verify_standard_agent(&executable)?;
        }
        let mut command = self.service.agent_command_for(&executable)?;
        if let Some((archive, sha, generation)) = archive {
            command.args(archive_args(
                "preflight",
                archive,
                sha,
                generation,
                plugins.iter().map(|c| c.id.as_str()),
            ));
        } else {
            command.args(["plugin", "preflight"]);
        }
        let output = command.output().context("无法运行目标 Agent 的离线预检")?;
        ensure!(
            output.status.success(),
            "目标框架拒绝此方案（{}）：{}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        );
        let reply: Preflight =
            serde_json::from_slice(&output.stdout).context("目标 Agent 未返回有效预检回执")?;
        ensure!(reply.compatible, "目标 Agent 未确认此方案兼容");
        Ok(())
    }

    pub(crate) fn verify_signing_agent(&self, executable: &Path) -> Result<()> {
        let output = self
            .service
            .agent_command_for(executable)?
            .arg("package-update-preflight")
            .output()
            .context("无法核对 Agent 的所有者签名能力")?;
        let key_id = release_key_id(&build_public_key()?);
        let info: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap_or_default();
        ensure!(
            output.status.success()
                && info["handoffVersion"] == 1
                && info["pluginSigningProtocol"] == 1
                && info["pluginSigningKeyId"] == key_id,
            "目标 Agent 不支持同一所有者的强制验签；请先使用同批可信安装器更新 Agent 本体"
        );
        Ok(())
    }

    fn verify_standard_agent(&self, executable: &Path) -> Result<()> {
        let output = self
            .service
            .agent_command_for(executable)?
            .arg("release-info")
            .output()
            .context("无法核对 Agent 的标准部署协议")?;
        let info: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap_or_default();
        ensure!(
            output.status.success()
                && info["standardDeploymentProtocol"] == policy::STANDARD_DEPLOYMENT_PROTOCOL,
            "目标 Agent 不支持标准部署协议；请使用同批可信离线包选中兼容的 Agent 本体"
        );
        Ok(())
    }

    pub(crate) fn archive_for_agent(
        &self,
        package: &PinnedPackage,
    ) -> Result<tempfile::NamedTempFile> {
        let mut archive = tempfile::Builder::new()
            .prefix("verified-original-")
            .tempfile_in(self.service.management())?;
        package.copy_snapshot(archive.as_file_mut())?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            archive
                .as_file()
                .set_permissions(fs::Permissions::from_mode(0o644))?;
        }
        archive.as_file().sync_all()?;
        state::verify_digest(archive.path(), package.fingerprint())?;
        Ok(archive)
    }

    pub fn deploy_package_updater(&self) -> Result<()> {
        let _lock = self.lock()?;
        self.no_pending()?;
        let record = self.need_record()?;
        self.files.verify_build(AGENT, &record.agent)?;
        crate::package_updater::deploy(&self.service)?;
        if running(&self.service.status()?) {
            crate::platform::autostart(Target::Agent, true)?;
        }
        Ok(())
    }

    pub fn recover(&self) -> Result<()> {
        let _lock = self.lock()?;
        if crate::package_updater::recover_locked(self)? {
            return Ok(());
        }
        self.recover_locked()?;
        if crate::package_updater::has_pending(&self.service)? {
            crate::package_updater::process_request_locked(self)?;
        }
        Ok(())
    }

    fn finish_committed(&self, tx: &Transaction) -> Result<()> {
        #[cfg(target_os = "linux")]
        if let Some(switch) = &tx.executor_switch {
            let node = file_manager::node(&self.service.state())?;
            ensure!(
                node == switch.node
                    && file_manager::bound_build(&node, file_manager::service_peer()?, false)?
                        == (switch.candidate.clone(), switch.generation.clone()),
                "提交的文件执行器或授权代次不符，保留恢复资料"
            );
        }
        if tx.activate_standard {
            self.mark_standard_for(&tx.next.agent)?;
            policy::clear_standard_pending(self.service.root())?;
        }
        self.files.cleanup_transaction()
    }

    pub(super) fn recover_locked(&self) -> Result<()> {
        let Some(mut tx) = self.files.transaction()? else {
            return Ok(());
        };
        let record = self.files.record()?;
        if record.as_ref() == Some(&tx.next) {
            if tx.old.is_none() {
                crate::platform::sync_boot_after_install(Target::Agent, true);
            }
            return self.finish_committed(&tx);
        }
        if !tx.applying {
            if tx.activate_standard {
                policy::clear_standard_pending(self.service.root())?;
            }
            return self.files.cleanup_transaction();
        }
        ensure!(
            record == tx.old,
            "当前记录并非原版本或候选版本；不进行盲目恢复"
        );
        if tx.guarded_switch_started == Some(false) {
            if tx.activate_standard {
                policy::clear_standard_pending(self.service.root())?;
            }
            if tx.was_running {
                let old = tx.old.as_ref().context("恢复原运行状态缺少 Agent 记录")?;
                if !running(&self.service.status()?) {
                    self.service.start()?;
                }
                ensure!(
                    Some(&self.wait_ready(&old.agent)?.node_id) == tx.node_id.as_ref(),
                    "恢复后的节点身份与原事务不一致"
                );
            }
            return self.files.cleanup_transaction();
        }
        if tx.agent_change || tx.stop_for_offline_plugins {
            self.stop_checked()?;
        }
        #[cfg(target_os = "linux")]
        if let Some(switch) = &tx.executor_switch {
            ensure!(
                file_manager::node(&self.service.state())? == switch.node,
                "恢复的文件执行器不属于当前节点"
            );
            file_manager::switch_offline_executor(
                switch,
                file_manager::service_peer()?,
                &self.files.backup("gsm-file-executor"),
                true,
            )?;
        }
        if let Some(old) = &tx.old {
            if tx.agent_change {
                self.restore_binary(AGENT, Some(&old.agent), Some(&tx.next.agent))?;
            }
            if tx.client_change {
                self.restore_binary(CLIENT, old.client.as_ref(), tx.next.client.as_ref())?;
            }
            if tx.plugin_change {
                let guarded = tx.offline_selection.is_some()
                    && (!tx.activate_standard
                        || self
                            .verify_standard_agent(&self.files.binary(AGENT))
                            .is_ok());
                if guarded {
                    self.setup_payload(&old.agent, SetupPayload::Restore)
                        .context("无法按原事务复原插件活动表")?;
                } else {
                    let snapshot = if tx.offline_selection.is_some() {
                        self.files.control.join(policy::SETUP_SNAPSHOT)
                    } else {
                        self.files.snapshot()
                    };
                    ensure!(state::regular(&snapshot)?, "缺少原插件快照");
                    self.agent(
                        &old.agent,
                        [
                            OsStr::new("plugin"),
                            OsStr::new("restore"),
                            snapshot.as_os_str(),
                        ],
                    )
                    .context("无法复原插件活动表")?;
                }
                self.remove_new_plugins(&old.agent, &tx.new_plugins, guarded)?;
            }
            if tx.activate_standard {
                policy::clear_standard_pending(self.service.root())?;
            }
            if tx.was_running {
                if !running(&self.service.status()?) {
                    self.service.start()?;
                }
                let health = self.wait_ready(&old.agent)?;
                ensure!(
                    Some(&health.node_id) == tx.node_id.as_ref(),
                    "回退后的节点身份不一致"
                );
                if tx.plugin_change {
                    ensure!(
                        self.plugins(&old.agent)?.values().all(|p| if p.enabled {
                            p.ready || p.problem.is_some()
                        } else {
                            !p.ready && p.generation.is_none()
                        }),
                        "回退后仍有插件未就绪"
                    );
                }
            }
        } else {
            crate::package_updater::uninstall(&self.service)?;
            #[cfg(target_os = "linux")]
            if tx.new_plugins.iter().any(|id| id == FILE_PLUGIN)
                && state::regular(&self.service.state().join("node-identity.json"))?
            {
                file_manager::uninstall(&file_manager::node(&self.service.state())?)?;
            }
            if tx.plugin_change && state::regular(&self.files.binary(AGENT))? {
                self.remove_all_plugins(
                    &tx.next.agent,
                    tx.offline_selection
                        .as_ref()
                        .map(|_| cleanup_payload as fn(String) -> SetupPayload),
                )?;
                self.remove_new_plugins(
                    &tx.next.agent,
                    &tx.new_plugins,
                    tx.offline_selection.is_some(),
                )?;
            }
            if !matches!(self.service.status()?, Status::Missing) {
                self.service.unregister()?;
            }
            self.restore_binary(AGENT, None, Some(&tx.next.agent))?;
            if tx.client_change {
                self.restore_binary(CLIENT, None, tx.next.client.as_ref())?;
            }
            self.remove_owned_state()?;
            if tx.activate_standard {
                policy::clear_standard_pending(self.service.root())?;
            }
        }
        tx.applying = false;
        self.files.journal(&tx)?;
        self.files.cleanup_transaction()?;
        Ok(())
    }

    fn restore_binary(&self, id: &str, old: Option<&Build>, next: Option<&Build>) -> Result<()> {
        if let Some(old) = old {
            if self.files.verify_build(id, old).is_ok() {
                return Ok(());
            }
            if state::regular(&self.files.binary(id))? {
                self.files
                    .verify_build(id, next.context("缺少候选版本摘要")?)?;
            }
            state::publish_binary(
                &self.files.backup(id),
                &self.files.binary(id),
                &old.digest,
                true,
            )
        } else {
            self.remove_binary(id, next)
        }
    }

    fn remove_binary(&self, id: &str, build: Option<&Build>) -> Result<()> {
        if let Some(build) = build {
            let path = self.files.binary(id);
            if state::regular(&path)? {
                self.files.verify_build(id, build)?;
                state::remove_file(&path)?;
            }
        }
        Ok(())
    }

    fn remove_new_plugins(&self, build: &Build, ids: &[String], standard: bool) -> Result<()> {
        if ids.is_empty() {
            return Ok(());
        }
        let active = self.plugins(build)?;
        for id in ids {
            ensure!(
                !active.contains_key(id),
                "候选 {id} 仍在活动表，拒绝清理可能在用的版本目录"
            );
            if standard {
                self.setup_payload(build, cleanup_payload(id.clone()))?;
            } else {
                self.agent(build, ["plugin", "uninstall", "--id", id])?;
            }
            self.service.remove_plugin_owner(id)?;
        }
        Ok(())
    }

    fn remove_all_plugins(
        &self,
        build: &Build,
        operation: Option<fn(String) -> SetupPayload>,
    ) -> Result<()> {
        let mut remaining = self.plugins(build)?;
        while !remaining.is_empty() {
            let id = remaining
                .keys()
                .find(|id| {
                    !remaining.values().any(|p| {
                        p.manifest
                            .as_ref()
                            .is_some_and(|m| m.dependencies.iter().any(|dep| &dep.id == *id))
                    })
                })
                .context("已装插件存在循环依赖，不能安全计算卸载顺序")?
                .clone();
            if let Some(operation) = operation {
                self.setup_payload(build, operation(id.clone()))?;
            } else {
                self.agent(build, ["plugin", "uninstall", "--id", &id])?;
            }
            self.service.remove_plugin_owner(&id)?;
            remaining.remove(&id);
        }
        ensure!(self.plugins(build)?.is_empty(), "卸载后仍有活动插件");
        Ok(())
    }

    pub fn remove_client(&self) -> Result<()> {
        let _lock = self.lock()?;
        self.no_pending()?;
        let old = self.need_record()?;
        ensure!(old.client.is_some(), "没有已装的调试客户端");
        let mut next = old.clone();
        next.client = None;
        next.revision = next.revision.checked_add(1).context("安装记录序号已用尽")?;
        // 客户端卸载只删除经摘要核对的一个文件；若落盘被中断，重试可收尾。
        self.remove_binary(CLIENT, old.client.as_ref())?;
        self.files.save(&next)
    }

    pub fn uninstall(&self) -> Result<()> {
        let _lock = self.lock()?;
        self.no_pending()?;
        let record = self.files.record()?;
        if state::directory(&self.files.root.join("state/plugin-owners"))? {
            let build = &record
                .as_ref()
                .context("存在独立的插件所有者，但已没有可核验的 Agent；请修复安装后再卸载")?
                .agent;
            self.agent(build, ["plugin", "removal-preflight"])?;
        }
        #[cfg(windows)]
        crate::platform::firewall::reconcile(Target::Agent, self.service.root(), None, false)
            .context("Agent 尚未卸载，防火墙清理未确认；请核对受管规则及管理员权限后重试卸载")?;
        self.stop_checked()?;
        self.ensure_no_foreign_agent()?;
        #[cfg(windows)]
        crate::platform::boot::uninstall(Target::Agent)?;
        if let Some(record) = &record {
            if state::regular(&self.files.binary(AGENT))? {
                let protected = !matches!(
                    plugin_policy::standard(Target::Agent, self.service.root()),
                    Ok(false)
                );
                let intent = self.files.control.join(policy::SETUP_REMOVAL);
                if protected {
                    state::write_settings(&intent, record)?;
                }
                let result =
                    self.remove_all_plugins(&record.agent, protected.then_some(remove_payload));
                if protected {
                    state::remove_file(&intent)?;
                }
                result?;
            } else {
                let catalog = self.files.root.join("state/active-plugins.json");
                if let Some(value) = state::read::<serde_json::Value>(&catalog)? {
                    ensure!(
                        value
                            .get("plugins")
                            .and_then(|v| v.as_object())
                            .is_some_and(|plugins| plugins.is_empty()),
                        "Agent 程序缺失，无法安全卸载其中的活动插件；请先用原包修复 Agent"
                    );
                }
            }
            self.remove_binary(CLIENT, record.client.as_ref())?;
        }
        self.service.remove_plugin_owner("process.native")?;
        #[cfg(target_os = "linux")]
        if state::regular(&self.service.state().join("node-identity.json"))? {
            file_manager::uninstall(&file_manager::node(&self.service.state())?)?;
        }
        self.service.unregister()?;
        if let Some(record) = &record {
            self.remove_binary(AGENT, Some(&record.agent))?;
        }
        self.remove_owned_state()?;
        crate::package_updater::uninstall(&self.service)?;
        self.files.cleanup_control()?;
        self.service.forget_registration()?;
        // 永远不递归删除用户选择的安装根。只移除已空的下级目录。
        state::remove_empty_dir(&self.files.root.join("bin"))?;
        println!("已移除所管理的组件和登记；保留不相关文件及安装根。");
        Ok(())
    }

    fn ensure_no_foreign_agent(&self) -> Result<()> {
        let dir = self.files.root.join("state");
        if state::directory(&dir)? {
            let path = dir.join("agent.lock");
            if state::regular(&path)? {
                let file = fs::File::options().read(true).write(true).open(path)?;
                fs2::FileExt::try_lock_exclusive(&file)
                    .context("有其他 Agent 持有此节点状态，未修改；请从原启动方式结束该实例")?;
            }
        }
        Ok(())
    }

    fn remove_owned_state(&self) -> Result<()> {
        self.ensure_no_foreign_agent()?;
        let dir = self.files.root.join("state");
        if !state::directory(&dir)? {
            return Ok(());
        }
        for file in OWNED_STATE {
            state::remove_file(&dir.join(file))?;
        }
        // 保留运行日志和插件配置；不跟随服务账号可写的下级目录清理路径。
        for child in [dir.join("plugins"), dir] {
            state::remove_empty_dir(&child)?;
        }
        Ok(())
    }

    pub fn reconfigure(&self, next: Service) -> Result<Self> {
        ensure!(
            self.service.root() == next.root(),
            "不能通过网络设置更改安装位置"
        );
        let _lock = self.lock()?;
        self.no_pending()?;
        let record = self.need_record()?;
        let status = self.service.status()?;
        ensure!(
            !matches!(status, Status::Starting | Status::Stopping),
            "Agent 正在切换状态，请稍后重试"
        );
        if self.service == next {
            return Ok(Self::new(next));
        }
        let before = if running(&status) {
            Some(self.health(&record.agent)?)
        } else {
            None
        };
        if before.is_some() {
            self.stop_checked()?;
        }
        let change = (|| -> Result<Self> {
            self.service.reconfigure(&next)?;
            let installation = Self::new(next);
            if let Some(old) = &before {
                installation.service.start()?;
                let new = installation.wait_ready(&record.agent)?;
                ensure!(
                    new.node_id == old.node_id && new.boot_id != old.boot_id,
                    "监听变更后的节点身份或启动标识不正确"
                );
            }
            Ok(installation)
        })();
        match change {
            Ok(installation) => {
                #[cfg(windows)]
                if self.service.listen() != installation.service.listen() {
                    crate::platform::firewall::after_commit(
                        Target::Agent,
                        self.service.root(),
                        installation.service.listen(),
                        true,
                    );
                }
                Ok(installation)
            }
            Err(error) => {
                let recovered = (|| -> Result<()> {
                    let service =
                        crate::platform::discover()?.context("没有找到登记，无法验证设置回退")?;
                    let current = Self::new(service);
                    if current.service != self.service {
                        current.stop_checked()?;
                        current.service.reconfigure(&self.service)?;
                    }
                    if let Some(old) = &before {
                        if !running(&self.service.status()?) {
                            self.service.start()?;
                        }
                        ensure!(
                            self.wait_ready(&record.agent)?.node_id == old.node_id,
                            "设置回退后的节点身份不正确"
                        );
                    }
                    Ok(())
                })();
                match recovered {
                    Ok(()) => Err(error).context("未应用配置，已恢复原接入设置"),
                    Err(recovery) => {
                        Err(error).context(format!("接入设置恢复未完成：{recovery:#}"))
                    }
                }
            }
        }
    }

    pub fn client_command(&self) -> Result<(PathBuf, PathBuf)> {
        let record = self.need_record()?;
        let build = record
            .client
            .context("未安装调试客户端；可从含此组件的离线包选择安装")?;
        self.files.verify_build(CLIENT, &build)?;
        Ok((self.files.binary(CLIENT), self.files.root.join("state")))
    }

    pub fn run_client(&self, wait: impl FnOnce() -> Result<()>) -> Result<()> {
        let (_, data) = self.client_command()?;
        let mut child = self
            .service
            .client_command()?
            .arg("--state")
            .arg(data)
            .stdin(Stdio::null())
            .spawn()
            .context("无法启动调试客户端")?;
        let waited = wait();
        match child.try_wait()? {
            Some(status) => ensure!(status.success(), "调试客户端已退出（{status}）"),
            None => {
                if let Err(error) = child.kill() {
                    ensure!(
                        child.try_wait()?.is_some(),
                        "无法结束本次启动的调试客户端：{error}"
                    );
                }
                child.wait()?;
            }
        }
        waited
    }
}

fn cleanup_payload(id: String) -> SetupPayload {
    SetupPayload::Cleanup { id }
}
fn remove_payload(id: String) -> SetupPayload {
    SetupPayload::Remove { id }
}

fn select<'a>(manifest: &'a ReleaseManifest, ids: &BTreeSet<String>) -> Result<Vec<&'a Component>> {
    let result: Vec<_> = manifest
        .components
        .iter()
        .filter(|c| ids.contains(&c.id))
        .collect();
    ensure!(result.len() == ids.len(), "含有离线包未提供或重复的组件 ID");
    Ok(result)
}

pub fn validate_dependencies(selected: &[&Component], old: Option<&Record>) -> Result<()> {
    let agent = old.is_some() || selected.iter().any(|c| c.id == AGENT);
    ensure!(agent, "首次安装必须从包中选择 Agent 框架；不会自动补装依赖");
    let ids: BTreeSet<&str> = selected.iter().map(|c| c.id.as_str()).collect();
    for component in selected {
        ensure!(
            matches!(component.kind.as_str(), "agent" | "devClient" | "plugin"),
            "尚未提供此类组件的安装：{}",
            component.id
        );
        for dep in &component.dependencies {
            let available = match dep.id.as_str() {
                AGENT => agent,
                CLIENT => old.is_some_and(|old| old.client.is_some()) || ids.contains(CLIENT),
                id => ids.contains(id),
            };
            ensure!(
                available,
                "{} 缺少依赖 {}；请明确选择所需组件",
                component.id,
                dep.id
            );
            if let Some(major) = dep.ipc_major {
                ensure!(
                    dep.id == AGENT && major == IPC_MAJOR_V1,
                    "{} 要求不兼容的 {} IPC 主版本 {major}",
                    component.id,
                    dep.id
                );
            }
        }
    }
    Ok(())
}

pub fn installed_build(record: Option<&Record>, plugins: &Plugins, id: &str) -> Option<Build> {
    match id {
        AGENT => record.map(|r| r.agent.clone()),
        CLIENT => record.and_then(|r| r.client.clone()),
        _ => plugins.get(id).map(|p| Build {
            version: p.plugin_version.clone(),
            digest: p.digest.clone(),
        }),
    }
}

pub fn component_build(component: &Component) -> Result<Build> {
    let digest = match component.kind.as_str() {
        "plugin" => component.package_digest.as_ref(),
        "agent" | "devClient" | "panel" => component
            .files
            .iter()
            .find(|file| file.path == component.path)
            .map(|file| &file.sha256),
        _ => bail!("未知组件类型 {}", component.kind),
    }
    .context("组件没有构建摘要")?;
    ensure!(state::valid_digest(digest), "组件构建摘要不合法");
    Ok(Build {
        version: component.version.clone(),
        digest: digest.clone(),
    })
}

pub(crate) fn archive_args<'a>(
    action: &str,
    path: &Path,
    sha: &str,
    unsigned_generation: Option<&str>,
    ids: impl IntoIterator<Item = &'a str>,
) -> Vec<OsString> {
    let mut args = vec![
        "plugin".into(),
        action.into(),
        "--archive".into(),
        path.into(),
        "--archive-sha256".into(),
        sha.into(),
    ];
    for id in ids {
        args.extend([OsString::from("--component"), id.into()]);
    }
    if let Some(generation) = unsigned_generation {
        args.extend(["--unsigned-policy-generation".into(), generation.into()]);
    }
    args
}

pub(crate) fn check_signing(
    package: &PinnedPackage,
    signature: &SignatureStatus,
    ids: &BTreeSet<String>,
    root: &Path,
    locked: bool,
) -> Result<Option<String>> {
    if let Some(key_id) = signature.key_id() {
        ensure!(
            key_id == release_key_id(&build_public_key()?),
            "原归档与安装器的受信所有者不符"
        );
        return Ok(None);
    }
    let ordinary = !ids.is_empty()
        && ids.iter().all(|id| {
            package.manifest().components.iter().any(|c| {
                &c.id == id
                    && c.kind == "plugin"
                    && !(cfg!(target_os = "linux") && c.id == FILE_PLUGIN)
            })
        });
    let policy = PluginPolicy::read(root)?;
    signature.require(!locked && ordinary && policy.allow_unsigned(), ordinary)?;
    Ok(policy.unsigned_generation)
}

pub fn validate_plugin_dependencies<'a>(
    selected: impl IntoIterator<Item = &'a Manifest>,
    installed: &Plugins,
    enable_docker: bool,
    file_authorized: bool,
) -> Result<BTreeMap<String, bool>> {
    let selected: BTreeMap<_, _> = selected
        .into_iter()
        .map(|m| (m.plugin_id.as_str(), m))
        .collect();
    let enabled: BTreeMap<_, _> = selected
        .values()
        .map(|m| {
            let active = target_plugin_enabled(
                &m.plugin_id,
                m.default_enabled.unwrap_or(true),
                installed.get(&m.plugin_id).map(|p| p.enabled),
                enable_docker,
                file_authorized,
            );
            (m.plugin_id.clone(), active)
        })
        .collect();
    for manifest in selected.values().filter(|m| enabled[&m.plugin_id]) {
        for dep in &manifest.dependencies {
            let id = dep.id.as_str();
            let target = selected
                .get(id)
                .map(|m| (m.version.as_str(), enabled[id]))
                .or_else(|| {
                    installed
                        .get(id)
                        .filter(|p| !p.uninstall_pending)
                        .map(|p| (p.plugin_version.as_str(), p.enabled))
                });
            let requirement = dep.version_requirement.as_deref();
            ensure!(
                target.is_some_and(|(v, _)| requirement
                    .is_none_or(|req| gsm_plugin_manifest::dependency_version_matches(req, v))),
                "{} 需要 {}{}（{}）；请返回同时勾选安装或更新 {}",
                manifest.plugin_id,
                id,
                requirement.map(|r| format!(" {r}")).unwrap_or_default(),
                target
                    .map(|(v, _)| format!("候选版本 {v}"))
                    .unwrap_or_else(|| "未安装".into()),
                id
            );
            ensure!(
                target.is_some_and(|(_, active)| active),
                "{} 需要启用 {}，但该插件将处于禁用状态；请返回调整勾选，或{}",
                manifest.plugin_id,
                id,
                if id == DOCKER_PLUGIN {
                    "确认 Docker 授权并启用 process.docker（已安装时请先在「管理插件」中启用）"
                } else {
                    "完成所需授权并在「管理插件」中启用该插件"
                }
            );
        }
    }
    Ok(enabled)
}

fn target_plugin_enabled(
    id: &str,
    default_enabled: bool,
    previous: Option<bool>,
    enable_docker: bool,
    file_authorized: bool,
) -> bool {
    if let Some(enabled) = previous {
        return enabled;
    }
    if id == DOCKER_PLUGIN {
        return enable_docker;
    }
    if id == FILE_PLUGIN {
        return if cfg!(target_os = "linux") {
            file_authorized
        } else {
            true
        };
    }
    default_enabled
}

fn check_plugins(
    before: &Plugins,
    after: &Plugins,
    targets: &BTreeMap<String, (Build, bool)>,
    running: bool,
    hot: bool,
    require_updated_ready: bool,
) -> Result<()> {
    let expected: BTreeSet<_> = before.keys().chain(targets.keys()).collect();
    ensure!(expected == after.keys().collect(), "插件列表与选择不一致");
    for (id, found) in after {
        let old = before.get(id);
        let updated = targets.get(id);
        let expected_enabled = if let Some((build, enabled)) = updated {
            ensure!(
                found.digest == build.digest && found.plugin_version == build.version,
                "插件 {id} 未切换到候选构建"
            );
            if hot
                && *enabled
                && let Some(old) = old
            {
                ensure!(found.generation != old.generation, "插件 {id} 未报告新代次");
            }
            *enabled
        } else {
            let old = old.context("未选插件缺少操作前记录")?;
            ensure!(
                old.digest == found.digest && old.plugin_version == found.plugin_version,
                "未选插件 {id} 被改变"
            );
            if hot {
                ensure!(
                    old.generation == found.generation && old.ready == found.ready,
                    "未选插件 {id} 的运行状态改变"
                );
            }
            old.enabled
        };
        ensure!(
            found.enabled == expected_enabled,
            "插件 {id} 的启用意图被意外修改"
        );
        if !expected_enabled {
            ensure!(
                !found.ready && found.generation.is_none(),
                "已禁用插件 {id} 不应产生就绪代次"
            );
        } else if running
            && require_updated_ready
            && (updated.is_some() || old.is_some_and(|p| p.ready))
        {
            ensure!(
                found.ready,
                "插件 {id} 未就绪：{}",
                found.problem.as_deref().unwrap_or("未返回原因")
            );
        }
    }
    Ok(())
}

pub fn running(status: &Status) -> bool {
    matches!(status, Status::Running { .. })
}

pub fn status_text(status: &Status) -> String {
    match status {
        Status::Missing => "未登记".into(),
        Status::Stopped => "已停止".into(),
        Status::Starting => "正在启动".into(),
        Status::Running { pid } => format!("运行中（PID {pid}）"),
        Status::Stopping => "正在停止".into(),
        Status::Failed(reason) => format!("异常：{reason}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn steam_checks_final_dependency_versions_and_enablement() -> Result<()> {
        let manifest = |id: &str, version: &str| Manifest {
            plugin_id: id.into(),
            version: version.into(),
            default_enabled: Some(true),
            ..Default::default()
        };
        let native = manifest("process.native", "0.3.8");
        let docker = manifest(DOCKER_PLUGIN, "0.2.13");
        let mut steam = manifest("steam.deployment", "0.1.8");
        steam.dependencies = [("process.native", ">=0.3.3"), (DOCKER_PLUGIN, ">=0.2.13")]
            .map(|(id, req)| gsm_plugin_manifest::Dependency {
                id: id.into(),
                version_requirement: Some(req.into()),
            })
            .into();
        let check_disabled = |error: anyhow::Error| {
            let message = error.to_string();
            assert!(
                message.contains(DOCKER_PLUGIN)
                    && message.contains("禁用")
                    && message.contains("Docker 授权"),
                "{message}"
            );
        };
        let all = [&steam, &native, &docker];
        check_disabled(
            validate_plugin_dependencies(all, &Plugins::new(), false, false).unwrap_err(),
        );
        validate_plugin_dependencies(all, &Plugins::new(), true, false)?;
        let missing =
            validate_plugin_dependencies([&steam, &native], &Plugins::new(), false, false)
                .unwrap_err();
        assert!(missing.to_string().contains("未安装"));

        let installed = |m: &Manifest, enabled: bool| -> Result<Plugin> {
            Ok(serde_json::from_value(serde_json::json!({
                "pluginId":m.plugin_id, "pluginVersion":m.version, "digest":"a".repeat(64),
                "ready":enabled, "enabled":enabled
            }))?)
        };
        let mut plugins = Plugins::from([
            (native.plugin_id.clone(), installed(&native, true)?),
            (docker.plugin_id.clone(), installed(&docker, false)?),
        ]);
        check_disabled(validate_plugin_dependencies([&steam], &plugins, false, false).unwrap_err());
        check_disabled(
            validate_plugin_dependencies([&steam, &docker], &plugins, true, false).unwrap_err(),
        );
        plugins.insert(docker.plugin_id.clone(), installed(&docker, true)?);
        validate_plugin_dependencies([&steam], &plugins, false, false)?;
        plugins.get_mut(DOCKER_PLUGIN).unwrap().plugin_version = "0.2.12".into();
        let error = validate_plugin_dependencies([&steam], &plugins, false, false).unwrap_err();
        assert!(error.to_string().contains("process.docker >=0.2.13"));
        validate_plugin_dependencies([&steam, &docker], &plugins, false, false)?;
        plugins.insert(steam.plugin_id.clone(), installed(&steam, false)?);
        validate_plugin_dependencies([&steam], &plugins, false, false)?;
        Ok(())
    }

    #[test]
    fn accepts_new_disabled_plugin_without_worker_but_rejects_an_accidental_launch() -> Result<()> {
        let build = Build {
            version: "0.1.0".into(),
            digest: "a".repeat(64),
        };
        let before = BTreeMap::new();
        let mut after: Plugins = BTreeMap::from([(
            "demo".into(),
            serde_json::from_value(serde_json::json!({
                "pluginId": "demo", "pluginVersion": build.version, "digest": build.digest,
                "generation": null, "ready": false, "enabled": false
            }))?,
        )]);
        let targets = BTreeMap::from([("demo".into(), (build, false))]);
        check_plugins(&before, &after, &targets, true, true, true)?;
        after.get_mut("demo").unwrap().generation = Some(1);
        assert!(check_plugins(&before, &after, &targets, true, true, true).is_err());
        Ok(())
    }

    #[test]
    fn reload_accepts_same_generation_and_requires_ready_same_package() -> Result<()> {
        let before: Plugin = serde_json::from_value(serde_json::json!({
            "pluginId": "demo", "pluginVersion": "1", "digest": "same-package",
            "generation": 3, "ready": true, "enabled": true
        }))?;
        assert!(!before.custom_reload);
        assert!(before.config_path.is_none());
        let mut after = before.clone();
        check_reloaded(&before, &after)?;
        after.generation = Some(4);
        check_reloaded(&before, &after)?;
        after.ready = false;
        assert!(check_reloaded(&before, &after).is_err());
        after.ready = true;
        after.digest = "different-package".into();
        assert!(check_reloaded(&before, &after).is_err());
        Ok(())
    }

    #[test]
    fn validates_only_selected_plugin_generations_and_untouched_workers() -> Result<()> {
        let plugin = |id: &str, digest: String, generation| Plugin {
            plugin_id: id.into(),
            plugin_version: "1".into(),
            digest,
            generation: Some(generation),
            worker_generation: Some(generation),
            ready: true,
            enabled: true,
            manifest: None,
            stopping_generations: Vec::new(),
            uninstall_pending: false,
            custom_reload: false,
            config_path: None,
            problem: None,
        };
        let original = "a".repeat(64);
        let update = "b".repeat(64);
        let untouched = plugin("untouched", original.clone(), 6);
        let before = BTreeMap::from([
            ("selected".into(), plugin("selected", original.clone(), 3)),
            ("untouched".into(), untouched.clone()),
        ]);
        let targets = BTreeMap::from([(
            "selected".into(),
            (
                Build {
                    version: "1".into(),
                    digest: update.clone(),
                },
                true,
            ),
        )]);
        let mut after = BTreeMap::from([
            ("selected".into(), plugin("selected", update, 4)),
            ("untouched".into(), untouched),
        ]);
        check_plugins(&before, &after, &targets, true, true, true)?;
        after.get_mut("untouched").unwrap().generation = Some(8);
        assert!(check_plugins(&before, &after, &targets, true, true, true).is_err());
        let mut after = before.clone();
        let installed = after.get_mut("selected").unwrap();
        installed.enabled = false;
        assert!(check_plugins(&before, &after, &BTreeMap::new(), true, false, false).is_err());
        Ok(())
    }

    #[test]
    fn new_plugins_use_defaults_but_preserve_existing_enablement_and_authorization_gates() {
        assert!(target_plugin_enabled(
            "terminal.pty",
            true,
            None,
            false,
            false
        ));
        assert!(!target_plugin_enabled(
            "demo.echo",
            false,
            None,
            false,
            false
        ));
        assert!(target_plugin_enabled(
            "plugin",
            true,
            Some(true),
            false,
            false
        ));
        assert!(!target_plugin_enabled(
            "plugin",
            true,
            Some(false),
            false,
            false
        ));
        assert!(!target_plugin_enabled(
            DOCKER_PLUGIN,
            true,
            None,
            false,
            false
        ));
        assert!(target_plugin_enabled(
            DOCKER_PLUGIN,
            true,
            None,
            true,
            false
        ));
        if cfg!(target_os = "linux") {
            assert!(!target_plugin_enabled(
                FILE_PLUGIN,
                true,
                None,
                false,
                false
            ));
            assert!(target_plugin_enabled(FILE_PLUGIN, true, None, false, true));
        } else {
            assert!(target_plugin_enabled(FILE_PLUGIN, true, None, false, false));
        }
    }
}
