use crate::{
    archive::{Component, Package},
    platform::{Service, Status},
    state::{self, AGENT, Build, CLIENT, Files, Record, Transaction},
};
use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;
use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::{OsStr, OsString},
    fs,
    net::SocketAddr,
    path::{Path, PathBuf},
    process::Stdio,
    thread,
    time::{Duration, Instant},
};

const READY_TIMEOUT: Duration = Duration::from_secs(70);
const IPC_MAJOR_V1: u32 = 1;
const OWNED_STATE: &[&str] = &[
    "node-identity.json",
    "connection-info.json",
    "active-node.json",
    "active-plugins.json",
    "agent.lock",
];

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Health {
    pub node_id: String,
    pub boot_id: String,
    pub agent_version: String,
    pub build_id: String,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Plugin {
    pub plugin_id: String,
    pub plugin_version: String,
    pub digest: String,
    pub generation: Option<u64>,
    pub ready: bool,
}

type Plugins = BTreeMap<String, Plugin>;

pub struct Installation {
    pub service: Service,
    pub files: Files,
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

    fn agent(
        &self,
        build: &Build,
        args: impl IntoIterator<Item = impl AsRef<OsStr>>,
    ) -> Result<Vec<u8>> {
        ensure!(
            state::directory(&self.files.root.join("bin"))?,
            "缺少程序目录"
        );
        self.files.verify_build(AGENT, build)?;
        let mut command = self.service.agent_command()?;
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

    fn wait_ready(&self, build: &Build) -> Result<Health> {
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
        let data = self.agent(build, ["plugin", "status"])?;
        #[derive(Deserialize)]
        struct Reply {
            plugins: Vec<Plugin>,
        }
        let reply: Reply = serde_json::from_slice(&data).context("Agent 未返回有效的插件状态")?;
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
        Ok(plugins)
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

    fn no_pending(&self) -> Result<()> {
        ensure!(
            self.files.transaction()?.is_none(),
            "上次更新未收尾；请先执行恢复"
        );
        Ok(())
    }

    pub fn start(&self) -> Result<Health> {
        let _lock = self.lock()?;
        self.no_pending()?;
        let record = self.need_record()?;
        self.files.verify_build(AGENT, &record.agent)?;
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

    pub fn stop(&self) -> Result<()> {
        let _lock = self.lock()?;
        self.no_pending()?;
        self.stop_checked()
    }

    fn stop_checked(&self) -> Result<()> {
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

    pub fn reload_or_remove(&self, id: &str, reload: bool) -> Result<()> {
        let _lock = self.lock()?;
        self.no_pending()?;
        let record = self.need_record()?;
        let before = self.plugins(&record.agent)?;
        let selected = before.get(id).context("未找到所选的插件")?;
        let health = if running(&self.service.status()?) {
            Some(self.health(&record.agent)?)
        } else {
            None
        };
        ensure!(
            !reload || health.is_some(),
            "停止状态没有可热重载的 Worker；启动后再试"
        );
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
            ensure!(
                found.ready
                    && found.digest == selected.digest
                    && found.generation != selected.generation,
                "热重载未得到新就绪代次"
            );
        } else {
            ensure!(!after.contains_key(id), "卸载后插件仍在安装表");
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

    pub fn apply(&self, package: &Package, ids: &BTreeSet<String>) -> Result<()> {
        let _lock = crate::platform::installation_lock()?;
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
        let mut chosen = select(package, ids)?;
        ensure!(!chosen.is_empty(), "没有选择组件");
        validate_dependencies(&chosen, before_record.as_ref())?;
        // 原始包首先校验并解到归档适配器的私有暂存，不触碰安装。
        let id_list: Vec<&str> = chosen
            .iter()
            .map(|component| component.id.as_str())
            .collect();
        let raw = package
            .stage(&id_list)
            .context("选定载荷未通过校验，未应用更新")?;
        self.service.prepare_root()?;
        self.no_pending()?;
        if let Some(old) = before_record.as_ref() {
            if !state::regular(&self.files.binary(AGENT))? {
                return self.repair_binary(old, &chosen, raw.path(), AGENT);
            }
            if old.client.is_some()
                && !state::regular(&self.files.binary(CLIENT))?
                && ids.contains(CLIENT)
            {
                return self.repair_binary(old, &chosen, raw.path(), CLIENT);
            }
        }
        let (old, before) = self.overview()?;
        ensure!(before_record == old, "安装在读取包期间变化，请重开选择菜单");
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
        chosen.retain(|c| {
            installed_build(old.as_ref(), &before, &c.id)
                .is_none_or(|old| Some(old) != component_build(c).ok())
        });
        if chosen.is_empty() {
            println!("所选组件均无变化，未修改安装。");
            return Ok(());
        }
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
            .map(|c| Ok((c.id.clone(), component_build(c)?)))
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
        };
        self.files.journal(&tx)?;
        let result = (|| -> Result<()> {
            self.backup(&tx)?;
            tx.applying = true;
            self.files.journal(&tx)?;
            if tx.agent_change && tx.was_running {
                self.stop_checked().context("无法停止旧 Agent")?;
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
            if !plugins.is_empty() {
                let staging = self.stage_plugins(raw.path(), &plugins)?;
                let mut args = vec![OsString::from("plugin"), OsString::from("apply")];
                for component in &plugins {
                    args.push(OsString::from("--package"));
                    args.push(staging.join(&component.path).into_os_string());
                }
                self.agent(&tx.next.agent, args)
                    .context("未能应用选定的插件")?;
            }
            if matches!(self.service.status()?, Status::Missing) {
                self.service.register().context("无法登记 Agent 后台托管")?;
            }
            let should_run = tx.old.is_none() || tx.was_running;
            let restarting = tx.agent_change && tx.was_running;
            if tx.old.is_none() || restarting {
                self.service.start().context("无法启动候选 Agent")?;
            }
            if should_run {
                let health = self.wait_ready(&tx.next.agent)?;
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
                should_run && !tx.agent_change,
            )?;
            self.files.save(&tx.next)?;
            Ok(())
        })();
        if let Err(error) = result {
            return match self.recover_locked() {
                Ok(()) => Err(error).context("未应用所选更新；已恢复操作前的安装状态"),
                Err(recovery) => Err(error).context(format!(
                    "恢复未完成：{recovery:#}。已保留恢复资料，重开入口后可重试恢复"
                )),
            };
        }
        self.files
            .cleanup_transaction()
            .context("安装已提交，但清理未完成；请在管理菜单执行恢复")?;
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

    fn ensure_unclaimed(&self) -> Result<()> {
        // 自选根允许带无关文件；只拒绝可能冒充受管状态的预置数据。
        if state::directory(&self.files.root)? {
            self.files.ensure_unclaimed_control()?;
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

    fn backup(&self, tx: &Transaction) -> Result<()> {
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
        Ok(())
    }

    fn stage_plugins(&self, original: &Path, plugins: &[&Component]) -> Result<PathBuf> {
        let staged = self.files.staging();
        fs::create_dir(&staged)?;
        self.service.prepare_staging(&staged)?;
        for plugin in plugins {
            for file in &plugin.files {
                let target = staged.join(&file.path);
                let parent = target.parent().context("插件载荷缺少父目录")?;
                fs::create_dir_all(parent)?;
                let input = original.join(&file.path);
                ensure!(state::regular(&input)?, "缺少已核验的插件载荷");
                fs::copy(input, &target)?;
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    fs::set_permissions(&target, fs::Permissions::from_mode(0o644))?;
                    let mut dir = parent;
                    while dir != staged {
                        fs::set_permissions(dir, fs::Permissions::from_mode(0o755))?;
                        dir = dir.parent().context("插件的暂存路径不在暂存根内")?;
                    }
                }
                state::verify_digest(&target, &file.sha256)?;
            }
        }
        Ok(staged)
    }

    pub fn recover(&self) -> Result<()> {
        let _lock = self.lock()?;
        self.recover_locked()
    }

    fn recover_locked(&self) -> Result<()> {
        let Some(mut tx) = self.files.transaction()? else {
            return Ok(());
        };
        let record = self.files.record()?;
        if record.as_ref() == Some(&tx.next) || !tx.applying {
            return self.files.cleanup_transaction();
        }
        ensure!(
            record == tx.old,
            "当前记录并非原版本或候选版本；不进行盲目恢复"
        );
        if tx.agent_change {
            self.stop_checked()?;
        }
        if let Some(old) = &tx.old {
            if tx.agent_change {
                self.restore_binary(AGENT, Some(&old.agent), Some(&tx.next.agent))?;
            }
            if tx.client_change {
                self.restore_binary(CLIENT, old.client.as_ref(), tx.next.client.as_ref())?;
            }
            if tx.plugin_change {
                ensure!(state::regular(&self.files.snapshot())?, "缺少原插件快照");
                self.agent(
                    &old.agent,
                    [
                        OsStr::new("plugin"),
                        OsStr::new("restore"),
                        self.files.snapshot().as_os_str(),
                    ],
                )
                .context("无法复原插件活动表")?;
                self.remove_new_plugins(&old.agent, &tx.new_plugins)?;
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
                        self.plugins(&old.agent)?.values().all(|p| p.ready),
                        "回退后仍有插件未就绪"
                    );
                }
            }
        } else {
            if tx.plugin_change && state::regular(&self.files.binary(AGENT))? {
                self.remove_all_plugins(&tx.next.agent)?;
                self.remove_new_plugins(&tx.next.agent, &tx.new_plugins)?;
            }
            if !matches!(self.service.status()?, Status::Missing) {
                self.service.unregister()?;
            }
            self.restore_binary(AGENT, None, Some(&tx.next.agent))?;
            if tx.client_change {
                self.restore_binary(CLIENT, None, tx.next.client.as_ref())?;
            }
            self.remove_owned_state()?;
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

    fn remove_new_plugins(&self, build: &Build, ids: &[String]) -> Result<()> {
        if ids.is_empty() {
            return Ok(());
        }
        let active = self.plugins(build)?;
        for id in ids {
            ensure!(
                !active.contains_key(id),
                "候选 {id} 仍在活动表，拒绝清理可能在用的版本目录"
            );
            self.agent(build, ["plugin", "uninstall", "--id", id])?;
        }
        Ok(())
    }

    fn remove_all_plugins(&self, build: &Build) -> Result<()> {
        for id in self.plugins(build)?.keys() {
            self.agent(build, ["plugin", "uninstall", "--id", id])?;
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
        self.stop_checked()?;
        self.ensure_no_foreign_agent()?;
        if let Some(record) = &record {
            if state::regular(&self.files.binary(AGENT))? {
                self.remove_all_plugins(&record.agent)?;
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
        if !matches!(self.service.status()?, Status::Missing) {
            self.service.unregister()?;
        }
        if let Some(record) = &record {
            self.remove_binary(AGENT, Some(&record.agent))?;
        }
        self.remove_owned_state()?;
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
        // 保留运行日志供审计；不跟随服务账号可写的下级目录清理路径。
        for child in [dir.join("plugins"), dir] {
            state::remove_empty_dir(&child)?;
        }
        Ok(())
    }

    pub fn reconfigure(&self, listen: SocketAddr, advertise: Option<&str>) -> Result<Self> {
        let _lock = self.lock()?;
        self.no_pending()?;
        let record = self.need_record()?;
        let status = self.service.status()?;
        ensure!(
            !matches!(status, Status::Starting | Status::Stopping),
            "Agent 正在切换状态，请稍后重试"
        );
        require_reachable_address(listen, advertise)?;
        if self.service.listen() == listen && self.service.advertise() == advertise {
            return Ok(Self::new(Service::new(
                &self.files.root,
                listen,
                advertise,
            )?));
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
            let installation = Self::new(self.service.reconfigure(listen, advertise)?);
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
            Ok(installation) => Ok(installation),
            Err(error) => {
                let recovered = (|| -> Result<()> {
                    let service =
                        crate::platform::discover()?.context("没有找到登记，无法验证设置回退")?;
                    let current = Self::new(service);
                    if current.service.listen() != self.service.listen()
                        || current.service.advertise() != self.service.advertise()
                    {
                        current.stop_checked()?;
                        current
                            .service
                            .reconfigure(self.service.listen(), self.service.advertise())?;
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

fn select<'a>(package: &'a Package, ids: &BTreeSet<String>) -> Result<Vec<&'a Component>> {
    let result: Vec<_> = package
        .manifest()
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
        "agent" | "devClient" => component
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

fn check_plugins(
    before: &Plugins,
    after: &Plugins,
    targets: &BTreeMap<String, Build>,
    running: bool,
    hot: bool,
) -> Result<()> {
    let expected: BTreeSet<_> = before.keys().chain(targets.keys()).collect();
    ensure!(expected == after.keys().collect(), "插件列表与选择不一致");
    for (id, found) in after {
        if let Some(build) = targets.get(id) {
            ensure!(
                found.digest == build.digest && found.plugin_version == build.version,
                "插件 {id} 未切换到候选构建"
            );
            if hot && let Some(old) = before.get(id) {
                ensure!(found.generation != old.generation, "插件 {id} 未报告新代次");
            }
        } else {
            let old = &before[id];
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
        }
        if running && (!hot || targets.contains_key(id)) {
            ensure!(found.ready, "插件 {id} 未就绪");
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

pub fn parse_advertise(text: &str) -> Result<Option<String>> {
    if text.is_empty() {
        return Ok(None);
    }
    let uri: http::Uri = text.parse().context("接入地址应为 https://主机名:端口")?;
    let authority = uri.authority().context("接入地址缺少主机名或 IP")?;
    ensure!(
        uri.scheme_str() == Some("https")
            && !authority.host().is_empty()
            && !authority.as_str().contains('@')
            && !authority.as_str().ends_with(':')
            && (authority.port().is_none() || authority.port_u16().is_some_and(|port| port != 0))
            && uri.query().is_none()
            && uri.path() == "/"
            && !text.contains('#'),
        "接入地址应为 https://主机名:端口，不含用户名、路径、查询或片段"
    );
    Ok(Some(text.to_owned()))
}

pub fn require_reachable_address(listen: SocketAddr, advertise: Option<&str>) -> Result<()> {
    ensure!(listen.port() != 0, "请选择一个固定的非零端口");
    ensure!(
        !listen.ip().is_unspecified() || advertise.is_some(),
        "监听所有网卡时需要填写客户端实际可访问的 HTTPS 地址"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_normal_access_addresses_and_rejects_ambiguous_uris() -> Result<()> {
        for address in [
            "https://node.internal:4941",
            "https://[::1]:4941",
            "https://192.0.2.4",
        ] {
            assert_eq!(parse_advertise(address)?.as_deref(), Some(address));
        }
        for address in [
            "http://node.internal",
            "https://u@node.internal",
            "https://node.internal:0",
            "https://node.internal/path",
            "https://node.internal?token=x",
        ] {
            assert!(parse_advertise(address).is_err(), "{address}");
        }
        assert!(require_reachable_address("0.0.0.0:4941".parse()?, None).is_err());
        require_reachable_address("0.0.0.0:4941".parse()?, Some("https://node.internal:4941"))
    }

    #[test]
    fn validates_only_selected_plugin_generations_and_untouched_workers() -> Result<()> {
        let plugin = |id: &str, digest: String, generation| Plugin {
            plugin_id: id.into(),
            plugin_version: "1".into(),
            digest,
            generation: Some(generation),
            ready: true,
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
            Build {
                version: "1".into(),
                digest: update.clone(),
            },
        )]);
        let mut after = BTreeMap::from([
            ("selected".into(), plugin("selected", update, 4)),
            ("untouched".into(), untouched),
        ]);
        check_plugins(&before, &after, &targets, true, true)?;
        after.get_mut("untouched").unwrap().generation = Some(8);
        assert!(check_plugins(&before, &after, &targets, true, true).is_err());
        Ok(())
    }
}
