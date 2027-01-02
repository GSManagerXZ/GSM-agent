use crate::{
    process::{self, Owner},
    release::{self, Binary, Release, Selection},
    signing::Development,
};
use anyhow::{Context, Result, anyhow, ensure};
use gsm_release_package::{ReleasePublicKey, VerifiedPackage};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::{
    collections::BTreeMap,
    ffi::OsStr,
    fs::{self, File, OpenOptions},
    net::{Ipv4Addr, SocketAddr},
    path::{Path, PathBuf},
    process::Command,
};

#[derive(Clone, Default, Deserialize, Serialize)]
struct Config {
    agent: Option<Binary>,
    client: Option<Binary>,
    #[serde(default)]
    plaintext: bool,
    listen: Option<SocketAddr>,
}

impl Config {
    fn listen(&self) -> SocketAddr {
        self.listen
            .unwrap_or_else(|| (Ipv4Addr::LOCALHOST, 0).into())
    }

    fn serve(&self, command: &mut Command) -> Result<()> {
        let listen = checked_listen(self.listen())?;
        command.args([
            "serve",
            "--listen",
            &listen.to_string(),
            "--log-level",
            "debug",
        ]);
        if self.plaintext {
            command.arg("--plaintext");
        }
        Ok(())
    }
}

fn checked_listen(address: SocketAddr) -> Result<SocketAddr> {
    let ip = address.ip().to_canonical();
    ensure!(
        !ip.is_unspecified(),
        "通配地址会监听全部网卡且无法直接登记，请改用本机的具体 IP 和端口"
    );
    ensure!(
        !matches!(address, SocketAddr::V6(addr) if addr.scope_id() != 0),
        "带接口范围编号的 IPv6 地址不能直接用作节点 URL，请改用不带范围编号的地址"
    );
    Ok(SocketAddr::new(ip, address.port()))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Health {
    node_id: String,
    boot_id: String,
    agent_version: String,
    build_id: String,
    pid: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PluginState {
    plugin_id: String,
    plugin_version: String,
    digest: String,
    generation: Option<u64>,
    ready: bool,
    #[serde(default = "legacy_enabled")]
    enabled: bool,
    #[serde(default)]
    problem: Option<String>,
}

#[cfg(target_os = "linux")]
fn verify_file_worker_drained(bytes: &[u8]) -> Result<()> {
    let reply: serde_json::Value = serde_json::from_slice(bytes)?;
    let plugins = reply
        .get("plugins")
        .and_then(|p| p.as_array())
        .context("缺少插件状态列表")?;
    if let Some(plugin) = plugins.iter().find(|p| p["pluginId"] == "file.manager") {
        ensure!(
            plugin["enabled"] == false
                && plugin["ready"] == false
                && plugin["generation"].is_null()
                && plugin["workerGeneration"].is_null()
                && plugin["stoppingGenerations"]
                    .as_array()
                    .is_none_or(Vec::is_empty),
            "旧文件 Worker 尚未排空；未撤销授权，请刷新状态后重试"
        );
    }
    Ok(())
}

fn legacy_enabled() -> bool {
    true
}

impl PluginState {
    fn status_label(&self) -> &'static str {
        match (self.enabled, self.ready) {
            (false, _) => "已禁用",
            (true, true) => "已就绪",
            (true, false) => "已启用但未就绪",
        }
    }
}

#[derive(Deserialize)]
struct Status {
    plugins: Vec<PluginState>,
}

type Plugins = BTreeMap<String, PluginState>;

pub fn exclusive(path: &Path) -> Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)?;
    file.try_lock()
        .with_context(|| format!("已有操作正在使用 {}，请稍后重试", path.display()))?;
    Ok(file)
}

fn read_optional<T: DeserializeOwned>(path: &Path) -> Result<Option<T>> {
    if !path.try_exists()? {
        return Ok(None);
    }
    release::read_json(path).map(Some)
}

pub struct Workspace {
    pub root: PathBuf,
    pub home: PathBuf,
    state: PathBuf,
}

impl Workspace {
    pub fn open(root: &Path) -> Result<Self> {
        let root = root.canonicalize().context("无法解析 Agent 源码目录")?;
        let home = root.join(".gsm-dev");
        let state = home.join("state");
        #[cfg(unix)]
        let created = {
            use std::os::unix::fs::DirBuilderExt;
            fs::DirBuilder::new().mode(0o700).create(&home)
        };
        #[cfg(not(unix))]
        let created = fs::create_dir(&home);
        match created {
            Ok(()) => (),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => (),
            Err(error) => return Err(error).context("无法建立开发目录"),
        }
        let metadata = fs::symlink_metadata(&home)?;
        ensure!(
            metadata.is_dir() && !metadata.file_type().is_symlink(),
            "开发目录必须是普通目录"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            ensure!(
                metadata.permissions().mode() & 0o077 == 0,
                "开发目录需由当前用户独占访问；请检查 .gsm-dev 权限"
            );
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt;
            ensure!(
                metadata.file_attributes() & 0x400 == 0,
                "开发目录不能是重解析点"
            );
        }
        Ok(Self { root, home, state })
    }

    pub fn logs(&self) -> PathBuf {
        self.state.join("logs")
    }
    fn lock(&self) -> Result<File> {
        exclusive(&self.home.join("session.lock"))
    }
    fn config(&self) -> Result<Config> {
        Ok(read_optional(&self.home.join("selected.json"))?.unwrap_or_default())
    }
    fn save(&self, config: &Config) -> Result<()> {
        release::write_json(&self.home.join("selected.json"), config)
    }
    fn owner_path(&self, label: &str) -> PathBuf {
        self.home.join(format!("{label}-owner.json"))
    }

    fn owner(&self, label: &str) -> Result<Option<Owner>> {
        let owner: Option<Owner> = read_optional(&self.owner_path(label))?;
        match owner {
            Some(owner) if owner.alive()? => Ok(Some(owner)),
            _ => Ok(None),
        }
    }

    fn command(&self, agent: &Binary) -> Command {
        let mut command = Command::new(&agent.path);
        command
            .current_dir(&self.home)
            .env_remove(release::SIGNING_KEY_ENV)
            .arg("--state")
            .arg(&self.state);
        command
    }

    fn local<T: AsRef<OsStr>>(
        &self,
        agent: &Binary,
        args: impl IntoIterator<Item = T>,
    ) -> Result<Vec<u8>> {
        let output = self
            .command(agent)
            .args(args)
            .output()
            .context("无法执行 Agent 本机命令")?;
        ensure!(
            output.status.success(),
            "Agent 本机命令失败（{}）：{}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        );
        Ok(output.stdout)
    }

    fn health(&self, agent: &Binary) -> Result<Health> {
        serde_json::from_slice(&self.local(agent, ["health"])?)
            .context("Agent 健康回执不是预期 JSON")
    }

    fn checked_health(&self, agent: &Binary, pid: u32) -> Result<Health> {
        let health = self.health(agent)?;
        ensure!(
            health.pid == pid
                && health.build_id == agent.sha256
                && health.agent_version == agent.version,
            "Agent 健康回执与预期 PID、运行构建或版本不符；不接管该进程"
        );
        Ok(health)
    }

    fn plugins(&self, agent: &Binary) -> Result<Plugins> {
        let status: Status = serde_json::from_slice(&self.local(agent, ["plugin", "status"])?)
            .context("Agent 插件状态不是预期 JSON")?;
        Ok(status
            .plugins
            .into_iter()
            .map(|plugin| (plugin.plugin_id.clone(), plugin))
            .collect())
    }

    fn running(&self, config: &Config) -> Result<Option<(Owner, Health)>> {
        let recorded = self.owner("agent")?;
        match (&config.agent, recorded) {
            (Some(agent), Some(owner)) => Ok(Some((
                owner.clone(),
                self.checked_health(agent, owner.pid)?,
            ))),
            (Some(agent), None) => {
                ensure!(
                    self.health(agent).is_err(),
                    "状态目录已有未被本菜单登记的 Agent；不接管、不重启"
                );
                Ok(None)
            }
            (None, Some(_)) => Err(anyhow!(
                "本地 Agent 进程存在，但所选构建记录缺失；不接管、不重启"
            )),
            (None, None) => Ok(None),
        }
    }

    fn ensure_agent_stopped(&self) -> Result<()> {
        let stopped = "开发节点仍在运行或正在启动；请先用开发菜单 3 → 3 停止本工作区开发会话再重试";
        ensure!(self.owner("agent")?.is_none(), "{stopped}");
        // 用 Agent 自身持有的租约检查，包括尚未就绪或未登记的进程。
        let path = self.state.join("agent.lock");
        let lease = match OpenOptions::new().read(true).write(true).open(&path) {
            Ok(lease) => lease,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error).context("无法打开开发节点租约"),
        };
        match fs2::FileExt::try_lock_exclusive(&lease) {
            Ok(()) => Ok(()),
            Err(error) if error.raw_os_error() == fs2::lock_contended_error().raw_os_error() => {
                anyhow::bail!("{stopped}")
            }
            Err(error) => Err(error).context("无法核对开发节点租约"),
        }
    }

    fn register(&self, name: &str, owner: &Owner) -> Result<()> {
        release::write_json(&self.owner_path(name), owner)
    }

    fn registration(&self, config: &Config) -> Result<String> {
        #[derive(Deserialize)]
        struct Access {
            endpoint: String,
        }
        // 接入文件还含令牌；只显示经核对的协议、IP 和实际端口。
        let file = File::open(self.state.join("connection-info.json"))
            .context("无法打开 Agent 接入信息；请核对状态目录后重试")?;
        let access: Access = serde_json::from_reader(std::io::BufReader::new(file))
            .map_err(|_| anyhow!("Agent 接入信息格式无效；请核对状态目录后重试"))?;
        let scheme = if config.plaintext { "http" } else { "https" };
        let listen = config.listen();
        let actual = access
            .endpoint
            .strip_prefix(&format!("{scheme}://"))
            .and_then(|addr| addr.parse::<SocketAddr>().ok());
        ensure!(
            actual.is_some_and(|addr| addr.ip() == listen.ip()
                && addr.port() != 0
                && (listen.port() == 0 || addr.port() == listen.port())),
            "运行中的 Agent 接入地址与开发设置 {scheme}://{listen} 不符；请用菜单 3 → 3 停止开发会话，核对设置后用 1 重新启动"
        );
        Ok(access.endpoint)
    }

    fn launch_agent(&self, agent: &Binary, config: &Config) -> Result<(Owner, Health)> {
        ensure!(
            release::digest(&agent.path)? == agent.sha256,
            "Agent 载荷已变化：{}",
            agent.path.display()
        );
        let mut command = process::detached(&agent.path, &self.home);
        config.serve(command.arg("--state").arg(&self.state))?;
        let mut ready = None;
        let owner = process::launch(&mut command, &agent.path, None, "Agent", |pid| {
            ready = Some((self.checked_health(agent, pid)?, self.registration(config)?));
            Ok(())
        })
        .with_context(|| {
            format!(
                "启动开发 Agent 失败（监听 {}）；请核对本机 IP 和端口，必要时用 3 → 7 修改后重试",
                config.listen()
            )
        })?;
        if let Err(error) = self.register("agent", &owner) {
            let cleanup = self.stop_agent(agent, &owner);
            return Err(error).context(format!("进程登记失败；清理：{}", describe(&cleanup)));
        }
        let (health, endpoint) = ready.context("缺少 Agent 健康回执")?;
        println!("Agent 登记地址：{endpoint}");
        Ok((owner, health))
    }

    fn stop_agent(&self, binary: &Binary, owner: &Owner) -> Result<()> {
        if !owner.alive()? {
            return Ok(());
        }
        let health = self.checked_health(binary, owner.pid)?;
        self.local(binary, ["stop", "--boot-id", &health.boot_id])?;
        process::wait_stopped(owner, "Agent")
    }

    fn launch_client(&self, client: &Binary, preferred: Option<u16>) -> Result<Owner> {
        ensure!(
            release::digest(&client.path)? == client.sha256,
            "客户端载荷已变化：{}",
            client.path.display()
        );
        let port = preferred.map_or_else(process::port, Ok)?;
        let mut command = process::detached(&client.path, &self.home);
        command.arg("--state").arg(&self.state).args([
            "--listen-port",
            &port.to_string(),
            "--log-level",
            "debug",
        ]);
        let owner = process::launch(
            &mut command,
            &client.path,
            Some(port),
            "调试客户端",
            |_| process::web_ready(port),
        )?;
        if let Err(error) = self.register("client", &owner) {
            let cleanup = process::stop_client(&owner);
            return Err(error).context(format!("客户端登记失败；清理：{}", describe(&cleanup)));
        }
        Ok(owner)
    }

    pub fn start(&self, identity: &Development) -> Result<()> {
        let _lock = self.lock()?;
        let mut config = self.config()?;
        let was_new = config.agent.is_none();
        let repair_agent = selected_missing(&config.agent)?;
        let running = if repair_agent {
            self.ensure_agent_stopped()?;
            println!("已选 Agent 文件缺失，正在从当前源码重新构建……");
            config.agent = Some(
                release::rebuild_agent(&self.root, &self.home, &identity.public)
                    .context("恢复 Agent 构建失败；未改变已选构建")?,
            );
            None
        } else {
            self.running(&config)?
        };
        if running.is_some() {
            println!("Agent 登记地址：{}", self.registration(&config)?);
        }
        // 缺客户端记录时沿用首次构建流程；有记录时始终按源码检查。
        let latest_client = if let Some(selected) = &config.client {
            if selected.missing()? {
                println!("已选调试客户端文件缺失，正在从当前源码重新构建……");
            } else {
                println!("正在按当前工作区源码检查调试客户端（含前端页面）……");
            }
            Some(
                release::current_client(&self.root, &self.home, selected, &identity.public)
                    .context("调试客户端构建检查失败；未切换正在运行的客户端")?,
            )
        } else {
            None
        };
        let mut save_config = repair_agent;
        if config.agent.is_none() || config.client.is_none() {
            println!("缺少启动所需的产物，开始构建……");
            let selection = Selection {
                agent: config.agent.is_none(),
                client: config.client.is_none(),
                plugins: if was_new {
                    release::available(&self.root)?
                        .into_iter()
                        .filter(release::Plugin::default_selected)
                        .collect()
                } else {
                    vec![]
                },
            };
            let release =
                release::build_development(&self.root, &self.home, &selection, None, identity)?;
            let package = release.verify_for_development(&identity.public)?;
            let updated = candidate_config(&config, &release)?;
            verify_core_candidates(&config, &updated, &package)?;
            if was_new && !selection.plugins.is_empty() {
                let agent = updated.agent.as_ref().context("初次安装缺少 Agent")?;
                let snapshot = tempfile::tempdir_in(&self.home)?;
                let path = snapshot.path().join("plugins.json");
                self.snapshot(agent, &path)?;
                let before = self.plugins(agent)?;
                let plan = select_plugins(&selection, &release, &before, false, true, false);
                self.package_command(agent, "preflight", &release, plan.targets.keys().copied())?;
                let result = self
                    .apply_packages(agent, &release, plan.targets.keys().copied())
                    .and_then(|()| {
                        verify_plugins(&before, &self.plugins(agent)?, &plan.targets, false, false)
                    })
                    .and_then(|()| self.save(&updated));
                if let Err(error) = result {
                    return Err(error).context(format!(
                        "初次配置未完成；恢复：{}",
                        describe(&self.restore(agent, &path))
                    ));
                }
                #[cfg(target_os = "linux")]
                if plan.targets.contains_key("file.manager") {
                    self.save_file_setup_entry(&release)?;
                }
            } else {
                save_config = true;
            }
            config = updated;
        }
        if save_config {
            if repair_agent {
                self.ensure_agent_stopped()?;
            }
            self.save(&config)?;
        }
        let agent = config.agent.as_ref().context("缺少 Agent 构建")?;
        #[cfg(target_os = "linux")]
        if running.is_none() && self.home.join("file-executor-paused").try_exists()? {
            self.set_file_executor_running(true, Some(&identity.public))?;
            fs::remove_file(self.home.join("file-executor-paused"))?;
        }
        let new_agent = running.is_none();
        let (owner, health) = match running {
            Some(running) => running,
            None => self.launch_agent(agent, &config)?,
        };
        let client = (|| -> Result<_> {
            let previous = config.client.as_ref().context("缺少调试客户端构建")?;
            let selected = latest_client.as_ref().unwrap_or(previous);
            let save_selection = || -> Result<()> {
                if previous.path != selected.path || previous.sha256 != selected.sha256 {
                    let mut next = config.clone();
                    next.client = Some(selected.clone());
                    self.save(&next)?;
                }
                Ok(())
            };
            let old = self.owner("client")?;
            let port = old
                .as_ref()
                .map(|o| o.port.context("客户端登记缺少端口"))
                .transpose()?;
            if let Some(owner) = &old {
                if owner.matches_binary(&selected.path)? {
                    process::web_ready(port.context("客户端缺少端口")?)?;
                    save_selection()?;
                    return Ok(owner.clone());
                }
                // 已登记的实际进程也可能仍是上一次离线更新前的构建。
                process::stop_client(owner)?;
            }
            let result = self.launch_client(selected, port).and_then(|owner| {
                if let Err(error) = save_selection() {
                    let stopped = process::stop_client(&owner);
                    return Err(error).context(format!(
                        "无法记录客户端选择，停止候选：{}",
                        describe(&stopped)
                    ));
                }
                Ok(owner)
            });
            match (result, old) {
                (Err(error), Some(owner)) => {
                    let restore = (|| -> Result<()> {
                        let path = owner.binary_path().to_owned();
                        let backup = Binary {
                            sha256: release::digest(&path)?,
                            path,
                            version: previous.version.clone(),
                        };
                        self.launch_client(&backup, port)?;
                        Ok(())
                    })();
                    Err(error).context(format!(
                        "最新客户端未能启用；恢复原客户端：{}",
                        describe(&restore)
                    ))
                }
                (other, _) => other,
            }
        })();
        let client = match client {
            Ok(client) => client,
            Err(error) if new_agent => {
                return Err(error).context(format!(
                    "启动客户端失败；停止本次 Agent：{}",
                    describe(&self.stop_agent(agent, &owner))
                ));
            }
            Err(error) => return Err(error),
        };
        println!(
            "Agent 已就绪：版本 {}，PID {}，启动标识 {}",
            health.agent_version, owner.pid, health.boot_id
        );
        let port = client.port.context("客户端登记缺少端口")?;
        println!("调试客户端（手动访问）：http://127.0.0.1:{port}/");
        Ok(())
    }

    pub fn stop(&self) -> Result<()> {
        let _lock = self.lock()?;
        let config = self.config()?;
        let running = self.running(&config)?;
        if let Some((owner, _)) = running {
            self.stop_agent(config.agent.as_ref().context("缺少 Agent 构建")?, &owner)?;
        }
        if let Some(client) = self.owner("client")? {
            process::stop_client(&client)?;
        }
        println!("本开发会话已停止。");
        Ok(())
    }

    pub fn stop_all(&self) -> Result<()> {
        let _lock = self.lock()?;
        let config = self.config()?;
        let running = self.running(&config)?;
        let has_runners = [
            "plugin-owners/terminal.pty",
            "plugin-owners/process.native",
            "terminal-pty",
            "process-native",
        ]
        .iter()
        .try_fold(false, |found, path| -> Result<bool> {
            Ok(found || self.state.join(path).try_exists()?)
        })?;
        if running.is_none() {
            self.ensure_agent_stopped()?;
        }
        if has_runners {
            let agent = config
                .agent
                .as_ref()
                .context("缺少可核验的开发 Agent 构建")?;
            self.stop_owners(agent, true)?;
        }
        if let Some((owner, _)) = running {
            self.stop_agent(config.agent.as_ref().context("缺少 Agent 构建")?, &owner)?;
        }
        if has_runners {
            self.stop_owners(config.agent.as_ref().context("缺少 Agent 构建")?, false)?;
        }
        if let Some(client) = self.owner("client")? {
            process::stop_client(&client)?;
        }
        #[cfg(target_os = "linux")]
        self.set_file_executor_running(false, None)?;
        println!("本工作区的 GSM 进程已停止，配置和授权已保留。");
        Ok(())
    }

    fn stop_owners(&self, agent: &Binary, check: bool) -> Result<()> {
        ensure!(
            release::digest(&agent.path)? == agent.sha256,
            "所选 Agent 构建摘要不符"
        );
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
        let output = self
            .local(agent, args)
            .context("无法确认独立 Runner；如当前选择的是旧框架，先应用新版框架")?;
        let reply: serde_json::Value = serde_json::from_slice(&output)?;
        ensure!(
            reply["checked"] == true && reply["stopped"] == !check,
            "未收到独立 Runner 的有效确认"
        );
        Ok(())
    }

    #[cfg(target_os = "linux")]
    fn set_file_executor_running(
        &self,
        running: bool,
        public: Option<&ReleasePublicKey>,
    ) -> Result<()> {
        #[derive(Deserialize)]
        struct Identity {
            #[serde(alias = "nodeId")]
            node_id: String,
        }
        let Some(identity) = read_optional::<Identity>(&self.state.join("node-identity.json"))?
        else {
            return Ok(());
        };
        let id = identity.node_id.replace('-', "").to_ascii_lowercase();
        ensure!(
            id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit()),
            "开发节点身份格式无效"
        );
        if !Path::new("/etc/gsm/file-manager")
            .join(format!("{id}.json"))
            .try_exists()?
        {
            return Ok(());
        }
        let helper = tempfile::tempdir_in(&self.home)?;
        let script =
            release::build_file_executor_manager(&self.root, &self.home, helper.path(), public)?;
        if !running {
            // 先记下恢复意图；即使管理员操作中途失败，下次启动也会尝试恢复。
            release::write_json(&self.home.join("file-executor-paused"), &true)?;
        }
        let status = Command::new("/bin/bash")
            .env_remove(release::SIGNING_KEY_ENV)
            .arg(script)
            .arg(if running {
                "--dev-file-resume"
            } else {
                "--dev-file-pause"
            })
            .arg(&self.state)
            .arg(&identity.node_id)
            .status()?;
        ensure!(
            status.success(),
            "未确认开发节点文件执行器{}（{status}）；可重试",
            if running { "恢复" } else { "停止" }
        );
        Ok(())
    }

    pub fn status(&self) -> Result<()> {
        let _lock = self.lock()?;
        let config = self.config()?;
        println!("开发状态目录：{}", self.state.display());
        println!("Agent 监听设置：{}（端口 0 表示自动分配）", config.listen());
        match self.running(&config)? {
            Some((owner, health)) => println!(
                "Agent：运行中，PID {}，节点 {}，启动标识 {}，版本 {}，构建 {}\nAgent 登记地址：{}",
                owner.pid,
                health.node_id,
                health.boot_id,
                health.agent_version,
                health.build_id,
                self.registration(&config)?
            ),
            None => println!("Agent：未运行"),
        }
        if let Some(client) = self.owner("client")? {
            println!(
                "调试客户端：PID {}，http://127.0.0.1:{}/",
                client.pid,
                client.port.context("客户端登记缺少端口")?
            );
        }
        if let Some(agent) = config.agent.as_ref() {
            println!("已选框架：{}（{}）", agent.version, agent.sha256);
            for plugin in self.plugins(agent)?.values() {
                println!(
                    "  {} {}，{}，代次 {}",
                    plugin.plugin_id,
                    plugin.plugin_version,
                    plugin.status_label(),
                    plugin
                        .generation
                        .map_or_else(|| "—".into(), |g| g.to_string())
                );
                if let Some(problem) = &plugin.problem {
                    println!("    原因：{problem}");
                }
            }
        }
        Ok(())
    }

    pub fn set_listen(
        &self,
        input: &str,
        confirm: impl FnOnce(&str) -> Result<bool>,
    ) -> Result<()> {
        let address = checked_listen(
            input
                .parse()
                .context("监听地址格式无效，请输入 IP:端口 或 [IPv6]:端口")?,
        )?;
        let _lock = self.lock()?;
        let mut config = self.config()?;
        self.ensure_agent_stopped()
            .context("未更改监听地址；停止后用 3 → 7 设置，再用 1 启动")?;
        if !address.ip().is_loopback() {
            if config.plaintext {
                println!(
                    "当前 HTTP 不加密令牌、管理数据和文件，也不验证节点身份；仅用于可信内网或加密隧道。可先用 3 → 5 切回 HTTPS。"
                );
            }
            if !confirm(&format!(
                "其他设备可能通过 {address} 访问开发 Agent；不会修改防火墙。确认保存？[y/N] "
            ))? {
                return Ok(());
            }
        }
        config.listen = Some(address);
        self.save(&config)?;
        println!(
            "已保存监听地址 {address}。用菜单 1 启动后，按实际登记地址更新面板原节点的协议、地址和端口，并核对证书指纹；不会自动修改面板登记。"
        );
        Ok(())
    }

    pub fn plaintext_mode(&self) -> Result<bool> {
        Ok(self.config()?.plaintext)
    }

    pub fn set_plaintext(&self, plaintext: bool) -> Result<()> {
        let _lock = self.lock()?;
        let mut config = self.config()?;
        if config.plaintext == plaintext {
            println!(
                "开发节点已使用 {}；设置未变化。",
                if plaintext {
                    "HTTP（明文）"
                } else {
                    "HTTPS"
                }
            );
            return Ok(());
        }
        let agent = config.agent.clone().context("请先构建并应用开发 Agent")?;
        let running = self.running(&config)?;
        if running.is_some() {
            self.registration(&config)?;
        }
        if plaintext {
            println!(
                "HTTP 明文会传输节点令牌、管理数据和文件内容，且不验证节点身份；仅用于可信内网或加密隧道。"
            );
        }
        if let Some((owner, _)) = &running {
            self.stop_agent(&agent, owner)?;
        }
        let previous = config.plaintext;
        config.plaintext = plaintext;
        if let Err(error) = self.save(&config) {
            if running.is_some() {
                config.plaintext = previous;
                let restored = self.launch_agent(&agent, &config);
                return Err(error).context(format!(
                    "保存开发传输模式失败；原模式恢复：{}",
                    describe(&restored.map(|_| ()))
                ));
            }
            return Err(error).context("保存开发传输模式失败");
        }
        if let Some((_, health)) = running {
            match self.launch_agent(&agent, &config) {
                Ok((_, actual)) if actual.node_id == health.node_id => {
                    println!(
                        "开发节点已切换为 {} 并重启；节点身份保持。调试客户端会重新连接。",
                        if plaintext {
                            "HTTP（明文）"
                        } else {
                            "HTTPS"
                        }
                    );
                }
                Ok((owner, _)) => {
                    let _ = self.stop_agent(&agent, &owner);
                    config.plaintext = previous;
                    self.save(&config)?;
                    let restored = self.launch_agent(&agent, &config);
                    anyhow::bail!(
                        "传输模式切换后节点身份变化；已回退原模式：{}",
                        describe(&restored.map(|_| ()))
                    );
                }
                Err(error) => {
                    config.plaintext = previous;
                    self.save(&config)?;
                    let restored = self.launch_agent(&agent, &config);
                    return Err(error).context(format!(
                        "开发节点传输模式切换失败；原模式恢复：{}",
                        describe(&restored.map(|_| ()))
                    ));
                }
            }
        } else {
            println!(
                "已设为 {}；下次从开发菜单启动时生效。",
                if plaintext {
                    "HTTP（明文）"
                } else {
                    "HTTPS"
                }
            );
        }
        Ok(())
    }

    pub fn enable_plugin(
        &self,
        choose: impl FnOnce() -> Result<Option<String>>,
        file_root: impl FnOnce() -> Result<Option<PathBuf>>,
    ) -> Result<()> {
        let _lock = self.lock()?;
        let config = self.config()?;
        let agent = config.agent.as_ref().context("请先安装开发 Agent")?;
        let before = self.plugins(agent)?;
        if before.is_empty() {
            println!("没有已安装的插件；请在编译打包菜单选择指定插件并确认补装。");
            return Ok(());
        }
        for plugin in before.values() {
            println!(
                "  {} {}，{}",
                plugin.plugin_id,
                plugin.plugin_version,
                plugin.status_label()
            );
        }
        let Some(id) = choose()? else { return Ok(()) };
        ensure!(before.contains_key(&id), "插件 {id} 未安装；请先明确补装");
        let running = self.running(&config)?;
        #[cfg(target_os = "linux")]
        if id == "file.manager" {
            let Some(root) = file_root()? else {
                return Ok(());
            };
            let (_, health) = running
                .as_ref()
                .context("请先启动开发节点，生成并核对节点身份")?;
            self.grant_files(&health.node_id, &root)?;
        }
        #[cfg(not(target_os = "linux"))]
        let _ = file_root;
        let selection = Selection::all(release::available(&self.root)?);
        self.local(agent, ["plugin", "enable", "--id", &id])?;
        let after = self.plugins(agent)?;
        let current = after.get(&id).context("启用后找不到插件记录")?;
        ensure!(
            current.enabled && current.digest == before[&id].digest,
            "插件启用状态或载荷不符"
        );
        if let Some((owner, health)) = running {
            let actual = self.checked_health(agent, owner.pid)?;
            ensure!(
                actual.boot_id == health.boot_id && actual.node_id == health.node_id,
                "启用期间节点发生切换，请刷新实际状态"
            );
            ensure!(
                current.ready && current.generation.is_some(),
                "已启用，但插件未就绪：{}",
                current.problem.as_deref().unwrap_or("未返回原因")
            );
            self.probes(agent, &selection, [id.as_str()])
                .context("启用已记录，但真实调用尚未通过")?;
            println!(
                "{id} 已就绪，代次 {}。请刷新调试客户端的节点能力。",
                current.generation.unwrap()
            );
        } else {
            println!("{id} 启用已记录，将在下次启动时生效；未启动 Agent。");
        }
        Ok(())
    }

    #[cfg(target_os = "linux")]
    pub fn revoke_file_grant(&self) -> Result<()> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Identity {
            node_id: String,
        }
        let _lock = self.lock()?;
        let config = self.config()?;
        let agent = config.agent.as_ref().context("请先安装开发 Agent")?;
        let identity: Identity = read_optional(&self.state.join("node-identity.json"))?
            .context("开发节点尚未生成身份")?;
        let running = self.running(&config)?;
        if let Some((_, health)) = &running {
            ensure!(
                health.node_id == identity.node_id,
                "当前开发节点身份与状态不一致"
            );
        } else {
            self.ensure_agent_stopped()?;
        }
        let script = self.file_setup_entry()?;
        if self
            .plugins(agent)?
            .get("file.manager")
            .is_some_and(|p| p.enabled)
        {
            self.local(agent, ["plugin", "disable", "--id", "file.manager"])?;
        }
        let bytes = self.local(agent, ["plugin", "status"])?;
        verify_file_worker_drained(&bytes)?;
        if let Some((owner, health)) = &running {
            let actual = self.checked_health(agent, owner.pid)?;
            ensure!(
                actual.boot_id == health.boot_id && actual.node_id == health.node_id,
                "排空期间开发节点发生切换"
            );
        }
        let status = Command::new("/bin/bash")
            .env_remove(release::SIGNING_KEY_ENV)
            .arg(script)
            .arg("--dev-file-revoke")
            .arg(&self.state)
            .arg(&identity.node_id)
            .status()?;
        ensure!(
            status.success(),
            "未确认授权已撤销（{status}）；文件插件保持禁用，可重试撤销"
        );
        Ok(())
    }

    #[cfg(target_os = "linux")]
    fn file_setup_entry(&self) -> Result<PathBuf> {
        let script: PathBuf = read_optional(&self.home.join("file-manager-setup.json"))?
            .context("请先从编译打包菜单选装文件管理（必要时重建原包）")?;
        ensure!(script.is_file(), "正式安装入口不存在；请恢复对应发布目录");
        Ok(script)
    }

    #[cfg(target_os = "linux")]
    fn grant_files(&self, node_id: &str, root: &Path) -> Result<()> {
        let script = self.file_setup_entry()?;
        let status = Command::new("/bin/bash")
            .env_remove(release::SIGNING_KEY_ENV)
            .arg(script)
            .arg("--dev-file-grant")
            .arg(&self.state)
            .arg(node_id)
            .arg(root)
            .status()?;
        ensure!(
            status.success(),
            "正式安装入口未能建立开发节点授权（{status}）"
        );
        Ok(())
    }

    fn snapshot(&self, agent: &Binary, snapshot: &Path) -> Result<()> {
        self.local(
            agent,
            [
                OsStr::new("plugin"),
                OsStr::new("snapshot"),
                snapshot.as_os_str(),
            ],
        )?;
        Ok(())
    }

    fn restore(&self, agent: &Binary, snapshot: &Path) -> Result<()> {
        self.local(
            agent,
            [
                OsStr::new("plugin"),
                OsStr::new("restore"),
                snapshot.as_os_str(),
            ],
        )?;
        Ok(())
    }

    fn apply_packages<'a>(
        &self,
        agent: &Binary,
        release: &Release,
        ids: impl IntoIterator<Item = &'a str>,
    ) -> Result<()> {
        self.package_command(agent, "apply", release, ids)
    }

    fn package_command<'a>(
        &self,
        agent: &Binary,
        operation: &str,
        release: &Release,
        ids: impl IntoIterator<Item = &'a str>,
    ) -> Result<()> {
        let ids: Vec<_> = ids.into_iter().collect();
        if ids.is_empty() && operation == "apply" {
            return Ok(());
        }
        let mut args = vec![OsStr::new("plugin"), OsStr::new(operation)];
        if !ids.is_empty() {
            args.extend([
                OsStr::new("--archive"),
                release.archive.as_os_str(),
                OsStr::new("--archive-sha256"),
                OsStr::new(&release.archive_sha256),
            ]);
            for id in ids {
                args.extend([OsStr::new("--component"), OsStr::new(id)]);
            }
        }
        let output = self.local(agent, args)?;
        if operation == "preflight" {
            let result: serde_json::Value =
                serde_json::from_slice(&output).context("目标 Agent 未返回有效的预检回执")?;
            ensure!(
                result
                    .get("compatible")
                    .and_then(serde_json::Value::as_bool)
                    == Some(true),
                "目标 Agent 未确认此方案兼容"
            );
        }
        Ok(())
    }

    pub fn update(
        &self,
        selection: &Selection,
        release: &Release,
        public: &ReleasePublicKey,
        explicit_plugins: bool,
        confirm: impl FnOnce() -> Result<bool>,
        confirm_enable: impl FnMut(&str, bool) -> Result<bool>,
    ) -> Result<()> {
        let _lock = self.lock()?;
        let old = self.config()?;
        let repair_agent = selected_missing(&old.agent)?;
        let package = release.verify_for_development(public)?;
        let next = candidate_config(&old, release)?;
        verify_core_candidates(&old, &next, &package)?;
        let agent = match next.agent.as_ref() {
            Some(agent) if !repair_agent || !agent.missing()? => agent,
            _ => {
                let reason = if repair_agent {
                    "已选 Agent 文件缺失；请先选菜单 1 恢复，或构建并应用框架"
                } else {
                    "当前开发环境尚未安装框架；请先构建并应用框架"
                };
                println!("{reason}。本次仅有插件，不能应用。");
                ensure!(!confirm()?, "插件压缩包已保留；{reason}");
                println!("未应用更新；压缩包已保留。");
                return Ok(());
            }
        };
        let running = if repair_agent {
            self.ensure_agent_stopped()?;
            None
        } else {
            self.running(&old)?
        };
        let old_client = self.owner("client")?;
        let control = if repair_agent {
            agent
        } else {
            old.agent.as_ref().unwrap_or(agent)
        };
        let before = self.plugins(control)?;
        let restarting = running.is_some() && changed(&old.agent, &next.agent);
        if restarting {
            self.registration(&old)?;
        }
        let client_changed = changed(&old.client, &next.client);
        let mut plan = select_plugins(
            selection,
            release,
            &before,
            running.is_some(),
            old.agent.is_none(),
            explicit_plugins,
        );
        println!("\n开发更新摘要：");
        println!(
            "  框架：{}",
            if repair_agent {
                "旧文件缺失，改用新构建供下次启动，不启动 Agent"
            } else if restarting {
                "版本变化，重新启动当前开发 Agent 一次"
            } else if running.is_some() {
                "不重启 Agent"
            } else {
                "未运行，不拉起 Agent"
            }
        );
        println!(
            "  客户端：{}",
            if client_changed && old_client.is_some() && running.is_some() {
                "更新并重新连接，保留访问地址"
            } else if client_changed {
                "仅为下次启动选择构建"
            } else {
                "不变"
            }
        );
        for (id, status) in &plan.summary {
            println!("  {id}：{status}");
        }
        if !confirm()? {
            println!("未应用更新；压缩包已保留。");
            return Ok(());
        }
        plan.confirm_new_workers(running.is_some(), confirm_enable)?;
        // 用户确认期间的变化不得应用；插件和文件执行器随后仍走各自原安装入口校验。
        ensure!(
            release::digest(&release.archive)? == package.fingerprint(),
            "确认后归档发生变化；未应用更新"
        );
        verify_core_candidates(&old, &next, &package)?;
        if repair_agent {
            self.ensure_agent_stopped()?;
        }
        #[cfg(target_os = "linux")]
        let file_candidate = release.components.iter().find(|c| c.id == "file.manager");
        if !changed(&old.agent, &next.agent) && !client_changed && plan.targets.is_empty() {
            #[cfg(target_os = "linux")]
            if file_candidate.is_some_and(|candidate| {
                before
                    .get("file.manager")
                    .is_some_and(|plugin| same_candidate(plugin, candidate))
            }) {
                self.save_file_setup_entry(release)?;
            }
            println!("无变化；无需应用更新。");
            return Ok(());
        }

        let snapshot = tempfile::tempdir_in(&self.home)?;
        let snapshot_path = snapshot.path().join("plugins.json");
        if !plan.targets.is_empty() {
            self.snapshot(control, &snapshot_path)?;
        }
        if changed(&old.agent, &next.agent) || !plan.targets.is_empty() {
            self.package_command(agent, "preflight", release, plan.targets.keys().copied())
                .context("目标 Agent 的插件预检未通过；未停止或切换旧 Agent")?;
        }
        let mut progress = Progress::default();
        let apply = (|| -> Result<()> {
            if restarting {
                let (owner, _) = running.as_ref().context("缺少运行中的 Agent")?;
                self.stop_agent(control, owner).context("停止旧框架失败")?;
                progress.old_stopped = true;
            }
            if !plan.targets.is_empty() {
                progress.plugins_touched = true;
                self.apply_packages(
                    if restarting || running.is_none() {
                        agent
                    } else {
                        control
                    },
                    release,
                    plan.targets.keys().copied(),
                )
                .context("插件候选应用失败")?;
            }
            let health = if restarting {
                let (owner, health) = self
                    .launch_agent(agent, &next)
                    .context("候选框架未能就绪")?;
                progress.new_agent = Some(owner);
                Some(health)
            } else {
                running
                    .as_ref()
                    .map(|(_, health)| self.checked_health(agent, health.pid))
                    .transpose()?
            };
            if let (Some((_, before)), Some(after)) = (&running, &health) {
                ensure!(before.node_id == after.node_id, "更新后节点身份不一致");
                ensure!(
                    (before.boot_id != after.boot_id) == restarting,
                    "更新的实际启动标识与重启计划不一致"
                );
            }
            let after = self.plugins(agent)?;
            verify_plugins(&before, &after, &plan.targets, health.is_some(), restarting)?;
            if health.is_some() {
                self.probes(
                    agent,
                    selection,
                    plan.targets
                        .keys()
                        .copied()
                        .filter(|id| after.get(*id).is_some_and(|p| p.enabled && p.ready)),
                )?;
            }
            if client_changed
                && running.is_some()
                && let Some(owner) = &old_client
            {
                process::stop_client(owner)?;
                progress.old_client_stopped = true;
                let client = next.client.as_ref().context("缺少客户端候选构建")?;
                progress.new_client = Some(self.launch_client(client, owner.port)?);
            }
            self.save(&next)?;
            if let Some(health) = &health {
                println!(
                    "应用已验证：Agent 版本 {}，运行构建 {}，启动标识 {}",
                    health.agent_version, health.build_id, health.boot_id
                );
            } else {
                println!("已更新下次启动所用的构建和插件记录；未启动任何进程。");
            }
            for id in plan.targets.keys() {
                if let Some(p) = after.get(*id) {
                    println!(
                        "  {} {}，{}，代次 {}",
                        p.plugin_id,
                        p.plugin_version,
                        if p.enabled && health.is_none() {
                            "下次启动生效"
                        } else {
                            p.status_label()
                        },
                        p.generation.map_or_else(|| "—".into(), |g| g.to_string())
                    );
                }
            }
            Ok(())
        })();
        if let Err(error) = apply {
            let recovered = (|| -> Result<()> {
                if let Some(client) = &progress.new_client {
                    process::stop_client(client)?;
                }
                if let Some(new_owner) = &progress.new_agent {
                    self.stop_agent(agent, new_owner)?;
                }
                if progress.plugins_touched {
                    self.restore(
                        if running.is_none() { agent } else { control },
                        &snapshot_path,
                    )?;
                }
                if let Some((old_owner, health)) = &running {
                    let recovered = if progress.old_stopped {
                        self.launch_agent(control, &old)?.1
                    } else {
                        self.checked_health(control, old_owner.pid)?
                    };
                    ensure!(
                        recovered.node_id == health.node_id,
                        "回退后的节点身份不一致"
                    );
                    println!(
                        "回退检查：运行版本 {}，构建 {}，启动标识 {}",
                        recovered.agent_version, recovered.build_id, recovered.boot_id
                    );
                }
                let restored = self.plugins(control)?;
                verify_restored(
                    &before,
                    &restored,
                    &plan.targets,
                    running.is_some(),
                    progress.old_stopped,
                )?;
                if running.is_some() {
                    self.probes(
                        control,
                        selection,
                        plan.targets
                            .keys()
                            .copied()
                            .filter(|id| restored.get(*id).is_some_and(|p| p.enabled && p.ready)),
                    )?;
                }
                if progress.old_client_stopped {
                    self.launch_client(
                        old.client.as_ref().context("缺少客户端原构建")?,
                        old_client.as_ref().and_then(|o| o.port),
                    )?;
                }
                Ok(())
            })();
            return match recovered {
                Ok(()) if repair_agent => {
                    Err(error).context("应用更新失败；已复核原插件选择，旧框架文件仍缺失")
                }
                Ok(()) => {
                    Err(error).context("应用更新失败；已复核恢复到更新前的可用构建和插件选择")
                }
                Err(recovery) => {
                    let retained = snapshot.keep();
                    Err(error).context(format!(
                        "应用更新失败；恢复未获验证：{recovery:#}。恢复资料：{}",
                        retained.display()
                    ))
                }
            };
        }
        #[cfg(target_os = "linux")]
        if file_candidate.is_some_and(|candidate| {
            self.plugins(agent).is_ok_and(|plugins| {
                plugins
                    .get("file.manager")
                    .is_some_and(|plugin| same_candidate(plugin, candidate))
            })
        }) {
            self.save_file_setup_entry(release)?;
        }
        Ok(())
    }

    #[cfg(target_os = "linux")]
    fn save_file_setup_entry(&self, release: &Release) -> Result<()> {
        let save = || -> Result<()> {
            let directory = release.archive.parent().context("签名归档缺少目录")?;
            ensure!(
                release.setup_entry.parent() == Some(directory)
                    && directory
                        .canonicalize()?
                        .starts_with(self.home.canonicalize()?)
                    && fs::symlink_metadata(&release.setup_entry)?.is_file(),
                "安装入口不是当前工作区内与签名归档同目录的普通文件"
            );
            release::write_json(
                &self.home.join("file-manager-setup.json"),
                &release.setup_entry,
            )
        };
        save().context("插件已应用，但未能记录匹配的安装入口；重新应用同一构建可重试")
    }

    fn probes<'a>(
        &self,
        agent: &Binary,
        selection: &Selection,
        ids: impl IntoIterator<Item = &'a str>,
    ) -> Result<()> {
        for id in ids {
            if let Some(probe) = selection
                .plugins
                .iter()
                .find(|p| p.id == id)
                .and_then(|p| p.probe.as_ref())
            {
                self.local(
                    agent,
                    [
                        "invoke",
                        "--plugin-id",
                        id,
                        "--action",
                        &probe.action,
                        "--input",
                        &serde_json::to_string(&probe.input)?,
                    ],
                )
                .with_context(|| format!("插件 {id} 的真实调用验证失败"))?;
            }
        }
        Ok(())
    }
}

fn describe(result: &Result<()>) -> String {
    match result {
        Ok(()) => "已确认".into(),
        Err(error) => format!("失败：{error:#}"),
    }
}

#[derive(Default)]
struct Progress {
    old_stopped: bool,
    new_agent: Option<Owner>,
    old_client_stopped: bool,
    new_client: Option<Owner>,
    plugins_touched: bool,
}

fn selected_missing(selected: &Option<Binary>) -> Result<bool> {
    selected.as_ref().map_or(Ok(false), Binary::missing)
}

fn candidate_config(old: &Config, release: &Release) -> Result<Config> {
    let mut next = old.clone();
    for c in &release.components {
        let target = match c.id.as_str() {
            "gsm-agent" => &mut next.agent,
            "gsm-dev-client" => &mut next.client,
            _ => continue,
        };
        let Some(file) = c.files.first() else {
            continue;
        };
        if let Some(old) = target.as_ref()
            && old.sha256 == file.sha256
            && !old.missing()?
        {
            continue;
        }
        *target = Some(Binary {
            path: release.stage.join(&c.path),
            version: c.version.clone(),
            sha256: file.sha256.clone(),
        });
    }
    Ok(next)
}

fn verify_core_candidates(old: &Config, next: &Config, package: &VerifiedPackage) -> Result<()> {
    for (id, before, after) in [
        ("gsm-agent", &old.agent, &next.agent),
        ("gsm-dev-client", &old.client, &next.client),
    ] {
        if changed(before, after) {
            let actual = after.as_ref().context("缺少所选核心构建")?;
            let expected = package
                .manifest()
                .components
                .iter()
                .find(|component| component.id == id)
                .and_then(|component| component.files.first())
                .context("签名归档缺少所选核心组件")?;
            ensure!(
                actual.sha256 == expected.sha256
                    && release::digest(&actual.path)? == expected.sha256,
                "本地核心候选与已签名载荷不符；未应用更新"
            );
        }
    }
    Ok(())
}

fn changed(old: &Option<Binary>, new: &Option<Binary>) -> bool {
    fn identity(binary: &Binary) -> (&Path, &str) {
        (&binary.path, &binary.sha256)
    }
    old.as_ref().map(identity) != new.as_ref().map(identity)
}

type Targets<'a> = BTreeMap<&'a str, &'a release::Component>;
struct Plan<'a> {
    targets: Targets<'a>,
    summary: Vec<(&'a str, &'static str)>,
    new_workers: Vec<&'a str>,
}

impl Plan<'_> {
    fn confirm_new_workers(
        &mut self,
        running: bool,
        mut confirm: impl FnMut(&str, bool) -> Result<bool>,
    ) -> Result<()> {
        for id in self.new_workers.drain(..) {
            if !confirm(id, running)? {
                self.targets.remove(id);
                println!("  {id}：未同意启用；不补装，离线包已保留。");
            }
        }
        Ok(())
    }
}

fn select_plugins<'a>(
    selection: &'a Selection,
    release: &'a Release,
    before: &Plugins,
    running: bool,
    first: bool,
    explicit_plugins: bool,
) -> Plan<'a> {
    let mut plan = Plan {
        targets: BTreeMap::new(),
        summary: vec![],
        new_workers: vec![],
    };
    for candidate in &selection.plugins {
        let id = candidate.id.as_str();
        if let Some(c) = release.components.iter().find(|c| c.id == id) {
            let label = match before.get(id) {
                None if !explicit_plugins && !candidate.default_selected() => {
                    "默认不安装；可从指定插件明确补装"
                }
                Some(old) if same_candidate(old, c) => "载荷未变化",
                Some(old) if !old.enabled => {
                    plan.targets.insert(id, c);
                    "更新文件并保持禁用，不启动 Worker"
                }
                Some(_) => {
                    plan.targets.insert(id, c);
                    if running {
                        "更新已启用插件"
                    } else {
                        "更新下次启动使用的插件"
                    }
                }
                None if explicit_plugins => {
                    plan.targets.insert(id, c);
                    if default_enabled(c) {
                        plan.new_workers.push(id);
                        "补装时将按清单启用；需要单独确认"
                    } else {
                        "补装但保持禁用；请从高级设置单独启用"
                    }
                }
                None if first => {
                    plan.targets.insert(id, c);
                    if default_enabled(c) {
                        "初次配置，将随下次启动启用"
                    } else {
                        "初次配置，安装但保持禁用"
                    }
                }
                None => "当前未安装，只保留离线包；可从指定插件明确补装",
            };
            plan.summary.push((id, label));
        }
    }
    plan
}

fn default_enabled(candidate: &release::Component) -> bool {
    candidate
        .plugin_manifest
        .as_ref()
        .and_then(|m| m.default_enabled)
        .unwrap_or(true)
}

fn same_candidate(old: &PluginState, c: &release::Component) -> bool {
    c.package_digest.as_deref() == Some(old.digest.as_str()) && c.version == old.plugin_version
}

fn verify_plugins(
    before: &Plugins,
    after: &Plugins,
    targets: &Targets<'_>,
    running: bool,
    restarted: bool,
) -> Result<()> {
    for (id, candidate) in targets {
        let state = after
            .get(*id)
            .with_context(|| format!("插件 {id} 未出现在实际记录"))?;
        ensure!(
            same_candidate(state, candidate),
            "插件 {id} 实际版本或包摘要不符"
        );
        let expected_enabled = before
            .get(*id)
            .map_or_else(|| default_enabled(candidate), |old| old.enabled);
        ensure!(
            state.enabled == expected_enabled,
            "插件 {id} 的启用意图与计划不符"
        );
        if !expected_enabled {
            ensure!(
                !state.ready && state.generation.is_none(),
                "已禁用插件 {id} 不应产生就绪代次"
            );
        } else if running {
            ensure!(
                state.ready && state.generation.is_some(),
                "插件 {id} 未就绪：{}",
                state.problem.as_deref().unwrap_or("未返回原因")
            );
            if !restarted && let Some(old) = before.get(*id) {
                ensure!(state.generation != old.generation, "插件 {id} 的代次未变化");
            }
        }
    }
    for (id, old) in before {
        if targets.contains_key(id.as_str()) {
            continue;
        }
        let state = after
            .get(id)
            .with_context(|| format!("未选中的插件 {id} 消失"))?;
        ensure!(
            state.digest == old.digest
                && state.plugin_version == old.plugin_version
                && state.enabled == old.enabled,
            "未选中的插件 {id} 变化"
        );
        if !restarted {
            ensure!(state == old, "未选中的插件 {id} 状态或代次变化");
        }
        if running && old.ready {
            ensure!(state.ready, "原本可用的插件 {id} 未恢复就绪");
        }
    }
    ensure!(
        after
            .keys()
            .all(|id| before.contains_key(id) || targets.contains_key(id.as_str())),
        "意外启用了未选中的插件"
    );
    Ok(())
}

fn verify_restored(
    before: &Plugins,
    after: &Plugins,
    targets: &Targets<'_>,
    running: bool,
    restarted: bool,
) -> Result<()> {
    ensure!(after.len() == before.len(), "回退后插件选择不一致");
    for (id, old) in before {
        let state = after
            .get(id)
            .with_context(|| format!("回退后缺少插件 {id}"))?;
        ensure!(
            state.digest == old.digest
                && state.plugin_version == old.plugin_version
                && state.enabled == old.enabled
                && (!running || !old.ready || state.ready),
            "插件 {id} 未恢复原构建或可用状态"
        );
        if !restarted && !targets.contains_key(id.as_str()) {
            ensure!(state == old, "未选中的插件 {id} 在回退时发生变化");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn listen_defaults_and_explicit_transport_use_the_same_serve_arguments() -> Result<()> {
        let mut config: Config = serde_json::from_str(r#"{"agent":null,"client":null}"#)?;
        let mut command = Command::new("agent");
        config.serve(&mut command)?;
        assert!(command.get_args().eq([
            "serve",
            "--listen",
            "127.0.0.1:0",
            "--log-level",
            "debug"
        ]));
        config.listen = Some("[2001:db8::1]:4321".parse()?);
        config.plaintext = true;
        let mut command = Command::new("agent");
        config.serve(&mut command)?;
        assert!(command.get_args().eq([
            "serve",
            "--listen",
            "[2001:db8::1]:4321",
            "--log-level",
            "debug",
            "--plaintext"
        ]));
        Ok(())
    }

    #[test]
    fn listen_requires_consent_and_exclusive_stopped_session() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let workspace = Workspace::open(tmp.path())?;
        let address = "192.0.2.1:4321";
        for invalid in [
            "0.0.0.0:0",
            "[::]:0",
            "[::ffff:0.0.0.0]:0",
            "[fe80::1%3]:1",
            "http://example.org",
            "127.0.0.1:65536",
        ] {
            assert!(workspace.set_listen(invalid, |_| Ok(true)).is_err());
        }
        workspace.set_listen(address, |_| Ok(false))?;
        assert!(workspace.config()?.listen.is_none());
        workspace.set_listen(address, |_| {
            std::thread::scope(|scope| {
                let other = scope.spawn(|| workspace.set_listen("127.0.0.1:0", |_| Ok(true)));
                assert!(other.join().unwrap().is_err());
            });
            Ok(true)
        })?;
        fs::create_dir(&workspace.state)?;
        let lease = File::create(workspace.state.join("agent.lock"))?;
        fs2::FileExt::try_lock_exclusive(&lease)?;
        let error = workspace
            .set_listen("127.0.0.1:0", |_| Ok(true))
            .unwrap_err();
        assert!(format!("{error:#}").contains("3 → 3"));
        assert_eq!(workspace.config()?.listen(), address.parse()?);
        drop(lease);
        workspace.set_listen("127.0.0.1:0", |_| unreachable!())?;
        assert_eq!(workspace.config()?.listen(), Config::default().listen());
        Ok(())
    }

    #[test]
    fn listen_registration_uses_actual_port_without_exposing_credentials() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let workspace = Workspace::open(tmp.path())?;
        fs::create_dir(&workspace.state)?;
        let path = workspace.state.join("connection-info.json");
        let mut config = Config::default();
        fs::write(
            &path,
            r#"{"endpoint":"https://127.0.0.1:4321","token":"secret"}"#,
        )?;
        assert_eq!(workspace.registration(&config)?, "https://127.0.0.1:4321");
        config.listen = Some("192.0.2.1:4321".parse()?);
        assert!(workspace.registration(&config).is_err());
        config.plaintext = true;
        for invalid in [
            "https://192.0.2.1:4321",
            "http://192.0.2.1:4322",
            "http://192.0.2.1:4321?token=secret",
        ] {
            release::write_json(&path, &serde_json::json!({"endpoint":invalid}))?;
            let error = workspace.registration(&config).unwrap_err();
            assert!(!format!("{error:#}").contains("secret"));
        }
        fs::write(
            &path,
            r#"{"endpoint":"http://192.0.2.1:4321","token":"secret"}"#,
        )?;
        assert_eq!(workspace.registration(&config)?, "http://192.0.2.1:4321");
        Ok(())
    }

    #[cfg(all(windows, target_arch = "x86_64"))]
    #[test]
    fn windows_steam_sideload_requires_separate_enable_consent() -> Result<()> {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let available = release::available(&root)?;
        let selected: Vec<_> = ["steam.deployment", "network.egress", "demo.echo"]
            .into_iter()
            .map(|id| {
                available
                    .iter()
                    .find(|plugin| plugin.id == id)
                    .unwrap()
                    .clone()
            })
            .collect();
        let release = Release {
            setup_entry: PathBuf::new(),
            archive: PathBuf::new(),
            archive_sha256: String::new(),
            stage: PathBuf::new(),
            components: selected
                .iter()
                .map(|plugin| release::Component {
                    id: plugin.id.clone(),
                    kind: "plugin".into(),
                    version: plugin.version.clone(),
                    path: plugin.id.clone(),
                    package_digest: Some("candidate".into()),
                    panel_schema: None,
                    plugin_manifest: Some(gsm_plugin_manifest::Manifest {
                        default_enabled: plugin.default_enabled,
                        ..Default::default()
                    }),
                    default_selected: None,
                    dependencies: vec![],
                    files: vec![],
                })
                .collect(),
        };
        let selection = Selection {
            agent: false,
            client: false,
            plugins: selected,
        };
        let native = PluginState {
            plugin_id: "process.native".into(),
            plugin_version: "0.3.4".into(),
            digest: "native".into(),
            generation: Some(1),
            ready: true,
            enabled: true,
            problem: None,
        };
        let before = Plugins::from([(native.plugin_id.clone(), native)]);
        let broad = select_plugins(&selection, &release, &before, true, false, false);
        assert!(broad.targets.is_empty());
        assert!(broad.new_workers.is_empty());

        let mut plan = select_plugins(&selection, &release, &before, true, false, true);
        let mut asked = Vec::new();
        plan.confirm_new_workers(true, |id, running| {
            assert!(running);
            asked.push(id.to_owned());
            Ok(id == "steam.deployment")
        })?;
        assert_eq!(asked, ["steam.deployment", "network.egress"]);
        assert_eq!(
            plan.targets.keys().copied().collect::<Vec<_>>(),
            ["demo.echo", "steam.deployment"]
        );
        let steam = plan.targets["steam.deployment"];
        let ready = PluginState {
            plugin_id: steam.id.clone(),
            plugin_version: steam.version.clone(),
            digest: "candidate".into(),
            generation: Some(2),
            ready: true,
            enabled: true,
            problem: None,
        };
        let steam_only = Targets::from([("steam.deployment", steam)]);
        let mut after = before.clone();
        after.insert(ready.plugin_id.clone(), ready);
        verify_plugins(&before, &after, &steam_only, true, false)?;
        assert!(verify_restored(&before, &after, &steam_only, true, false).is_err());
        verify_restored(&before, &before, &steam_only, true, false)?;

        let mut stopped = select_plugins(&selection, &release, &before, false, false, true);
        stopped.confirm_new_workers(false, |_, running| {
            assert!(!running);
            Ok(false)
        })?;
        assert_eq!(
            stopped.targets.keys().copied().collect::<Vec<_>>(),
            ["demo.echo"]
        );

        let mut rejected = select_plugins(&selection, &release, &before, true, false, true);
        assert!(
            rejected
                .confirm_new_workers(true, |_, _| anyhow::bail!("无法读取确认"))
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn updates_disabled_plugins_without_starting_them_and_keeps_unselected_ones() -> Result<()> {
        let plugins = serde_json::from_str(
            r#"[
            {"id":"changed","package":"changed","binary":"changed","version":"1"},
            {"id":"identical","package":"identical","binary":"identical","version":"1"},
            {"id":"inactive","package":"inactive","binary":"inactive","version":"1"},
            {"id":"absent","package":"absent","binary":"absent","version":"1","defaultSelected":false}
        ]"#,
        )?;
        let selection = Selection {
            agent: false,
            client: false,
            plugins,
        };
        let mut release = Release {
            setup_entry: PathBuf::new(),
            archive: PathBuf::new(),
            archive_sha256: String::new(),
            stage: PathBuf::new(),
            components: selection
                .plugins
                .iter()
                .map(|p| release::Component {
                    id: p.id.clone(),
                    kind: "plugin".into(),
                    version: "1".into(),
                    path: p.id.clone(),
                    package_digest: Some(if p.id == "identical" { "old" } else { "new" }.into()),
                    panel_schema: None,
                    plugin_manifest: None,
                    default_selected: None,
                    dependencies: vec![],
                    files: vec![],
                })
                .collect(),
        };
        let plugin = |id: &str, ready: bool| {
            (
                id.to_owned(),
                PluginState {
                    plugin_id: id.into(),
                    plugin_version: "1".into(),
                    digest: "old".into(),
                    generation: ready.then_some(1),
                    ready,
                    enabled: ready,
                    problem: None,
                },
            )
        };
        let before = BTreeMap::from([
            plugin("changed", true),
            plugin("identical", true),
            plugin("inactive", false),
            plugin("other", true),
        ]);
        let plan = select_plugins(&selection, &release, &before, true, false, false);
        assert_eq!(
            plan.targets.keys().copied().collect::<Vec<_>>(),
            ["changed", "inactive"]
        );
        let mut after = before.clone();
        after.get_mut("inactive").unwrap().digest = "new".into();
        let state = after.get_mut("changed").unwrap();
        state.digest = "new".into();
        state.generation = Some(2);
        assert!(verify_plugins(&before, &after, &plan.targets, true, false).is_ok());
        assert!(verify_restored(&before, &after, &plan.targets, true, false).is_err());
        after.get_mut("other").unwrap().generation = Some(3);
        assert!(verify_plugins(&before, &after, &plan.targets, true, false).is_err());

        release
            .components
            .iter_mut()
            .find(|c| c.id == "absent")
            .unwrap()
            .plugin_manifest = Some(gsm_plugin_manifest::Manifest {
            default_enabled: Some(false),
            ..Default::default()
        });
        let broad = select_plugins(&selection, &release, &before, true, false, false);
        assert!(!broad.targets.contains_key("absent"));
        let explicit = select_plugins(&selection, &release, &before, true, false, true);
        let new = explicit.targets["absent"];
        assert!(!default_enabled(new));
        after.get_mut("other").unwrap().generation = Some(1);
        let (id, mut inactive) = plugin("absent", false);
        inactive.digest = "new".into();
        after.insert(id, inactive);
        assert!(verify_plugins(&before, &after, &explicit.targets, true, false).is_ok());
        after.get_mut("absent").unwrap().enabled = true;
        assert!(verify_plugins(&before, &after, &explicit.targets, true, false).is_err());
        let fresh = select_plugins(&selection, &release, &Plugins::new(), false, true, false);
        assert!(!fresh.targets.contains_key("absent"));
        let fresh_explicit =
            select_plugins(&selection, &release, &Plugins::new(), false, true, true);
        assert!(fresh_explicit.targets.contains_key("absent"));
        Ok(())
    }

    #[test]
    fn identical_candidate_replaces_only_a_missing_selection() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let old_path = tmp.path().join("old");
        fs::write(&old_path, b"binary")?;
        let sha256 = release::digest(&old_path)?;
        let old = Config {
            agent: Some(Binary {
                path: old_path.clone(),
                version: "1".into(),
                sha256: sha256.clone(),
            }),
            client: None,
            plaintext: false,
            listen: None,
        };
        let candidate = tmp.path().join("new");
        fs::write(&candidate, b"binary")?;
        let release = Release {
            setup_entry: PathBuf::new(),
            archive: PathBuf::new(),
            archive_sha256: String::new(),
            stage: tmp.path().into(),
            components: vec![release::Component {
                id: "gsm-agent".into(),
                kind: "agent".into(),
                version: "1".into(),
                path: "new".into(),
                package_digest: None,
                panel_schema: None,
                plugin_manifest: None,
                default_selected: None,
                dependencies: vec![],
                files: vec![release::Payload {
                    path: "new".into(),
                    sha256,
                }],
            }],
        };
        assert!(!changed(
            &old.agent,
            &candidate_config(&old, &release)?.agent
        ));
        fs::remove_file(&old_path)?;
        let next = candidate_config(&old, &release)?;
        assert!(changed(&old.agent, &next.agent));
        assert_eq!(next.agent.unwrap().path, candidate);
        fs::create_dir(&old_path)?;
        assert!(candidate_config(&old, &release).is_err());
        Ok(())
    }

    #[test]
    fn agent_repair_refuses_an_active_node_lease() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let workspace = Workspace::open(tmp.path())?;
        assert!(workspace.ensure_agent_stopped().is_ok());
        fs::create_dir(&workspace.state)?;
        let file = File::create(workspace.state.join("agent.lock"))?;
        fs2::FileExt::try_lock_exclusive(&file)?;
        assert!(workspace.ensure_agent_stopped().is_err());
        drop(file);
        assert!(workspace.ensure_agent_stopped().is_ok());
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn file_grant_records_only_the_matching_release_entry() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let workspace = Workspace::open(tmp.path())?;
        let directory = workspace.home.join("release");
        fs::create_dir(&directory)?;
        let archive = directory.join("agent.tar.gz");
        let expected = directory.join("setup.sh");
        let mut release = Release {
            stage: directory.join("payload"),
            archive,
            archive_sha256: String::new(),
            setup_entry: tmp.path().join("setup.sh"),
            components: vec![],
        };
        fs::write(&release.setup_entry, b"wrong")?;
        assert!(workspace.save_file_setup_entry(&release).is_err());
        assert!(workspace.file_setup_entry().is_err());
        release.setup_entry = expected.clone();
        assert!(workspace.save_file_setup_entry(&release).is_err());
        fs::write(&expected, b"matching")?;
        workspace.save_file_setup_entry(&release)?;
        assert_eq!(workspace.file_setup_entry()?, expected);
        Ok(())
    }

    #[test]
    fn only_one_operation_may_hold_a_session_lock() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let path = tmp.path().join("lock");
        let lock = exclusive(&path)?;
        assert!(exclusive(&path).is_err());
        drop(lock);
        assert!(exclusive(&path).is_ok());
        Ok(())
    }
}
