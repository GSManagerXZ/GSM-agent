mod packages;
mod plugins;
pub mod term;
mod widgets;

use crate::{
    install::{self, Installation},
    panel::{self, PanelOverview, PanelState},
    platform::{self, Service, Status},
    plugin_policy::{self, EnableConfirmation, Target as PolicyTarget},
    state::Record,
    transport::Transport,
};
use anyhow::{Context, Result, bail, ensure};
use gsm_plugin_manifest::Manifest;
#[cfg(test)]
use std::collections::BTreeSet;
use std::{
    env::consts::{ARCH, OS},
    net::{IpAddr, Ipv4Addr, SocketAddr},
    path::{Path, PathBuf},
};
use term::{Theme, visible, visible_multiline};
use widgets::{Badge, SelectItem, ask_input, confirm, print_detail_box, select, wait_back};

const DEFAULT_PORT: u16 = 4941;
#[cfg(windows)]
const FIREWALL_REMOVE: &str =
    "卸载前将撤销对应部署的 Windows 防火墙受管规则，可能请求 UAC；清理失败将暂停该组件卸载。";
#[cfg(windows)]
const FIREWALL_SYNC: &str = "将同步已有 Windows 防火墙受管规则（回环则清除），可能请求 UAC；未设置规则时，请从「更新运行环境 → Windows 防火墙」按需应用。";
#[cfg(target_os = "linux")]
pub(super) const DOCKER_ACCESS_WARNING: &str =
    "访问 rootful Docker Engine 通常等同于宿主管理权限；仅在信任此节点所有管理客户端时授权。";
pub(super) const PLAINTEXT_WARNING: &str = "明文不加密节点令牌、管理请求、响应或浏览器文件传输，也无法验证节点身份。仅建议在可信内网或加密隧道内使用；不建议用于公网或不可信网络。";

pub(super) struct Menu {
    pub(super) source: PathBuf,
    pub(super) installation: Installation,
    pub(super) discovered: bool,
    pub(super) theme: Theme,
    deployment: plugin_policy::Options,
}

pub fn run(source: &Path, deployment: plugin_policy::Options) -> Result<()> {
    let service = Service::new(
        &platform::default_root()?,
        (Ipv4Addr::LOCALHOST, DEFAULT_PORT).into(),
        None,
        Transport::default(),
    )?;
    Menu {
        source: source.to_owned(),
        installation: Installation::new(service),
        discovered: false,
        theme: Theme::detect(),
        deployment,
    }
    .run()
}

struct Overview {
    agent: Result<Option<Record>>,
    panel: Result<Option<PanelOverview>>,
    agent_pending: Result<bool>,
    panel_pending: Result<bool>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ManageAction {
    Status,
    RecoverAgent,
    RecoverPanel,
    Power,
    PluginManage,
    PluginReload,
    UpdateFromPackage,
    Advanced,
    Credentials,
    Runtime,
    Remove,
    Exit,
}

impl Overview {
    fn first_install(&self, discovered: bool) -> bool {
        !discovered
            && matches!(self.agent, Ok(None))
            && matches!(self.panel, Ok(None))
            && matches!(self.agent_pending, Ok(false))
            && matches!(self.panel_pending, Ok(false))
    }

    fn management_items(&self, discovered: bool) -> (Vec<ManageAction>, Vec<SelectItem>) {
        use ManageAction::*;
        let mut items = vec![(
            Status,
            SelectItem::new("查看状态与已装插件")
                .with_summary("刷新安装状态，查看构建摘要和插件详情"),
        )];
        for (name, pending, action) in [
            ("Agent", &self.agent_pending, RecoverAgent),
            ("面板", &self.panel_pending, RecoverPanel),
        ] {
            let badge = match pending {
                Ok(false) => continue,
                Ok(true) => "待恢复",
                Err(_) => "状态未知",
            };
            items.push((
                action,
                SelectItem::new(format!("恢复或收尾未完成事务（{name}）"))
                    .with_badge(Badge::Warn(badge.into())),
            ));
        }
        items.push((
            Power,
            SelectItem::new("启动 / 停止 / 重启")
                .with_summary("控制面板或 Agent 节点服务的运行状态"),
        ));
        if discovered && !matches!(self.agent, Ok(None)) {
            items.push((
                PluginManage,
                SelectItem::new("管理插件")
                    .with_summary("选择插件查看详情、启用/禁用、热重载、卸载或从包增装插件"),
            ));
            items.push((
                PluginReload,
                SelectItem::new("热重载插件").with_summary("选择已启用插件重新加载配置或 Worker"),
            ));
        }
        items.push((
            UpdateFromPackage,
            SelectItem::new("从离线包安装 / 更新组件")
                .with_summary("使用空格勾选面板、Agent 或可选插件"),
        ));
        items.push((
            Advanced,
            SelectItem::new("高级设置")
                .with_summary("网络监听、HTTPS 证书、Agent 日志与调试客户端"),
        ));
        items.push((
            Credentials,
            SelectItem::new("重置本机凭据").with_summary("轮换 Agent 节点令牌或重置面板管理员密码"),
        ));
        items.push((
            Runtime,
            SelectItem::new("更新运行环境").with_summary(if cfg!(windows) {
                "Windows 防火墙、网页升级公钥与更新执行器"
            } else {
                "面板 systemd 同步、宿主权限协调、资源委派、网页升级公钥与更新执行器"
            }),
        ));
        if discovered && matches!(self.agent, Ok(None)) && matches!(self.panel, Ok(None)) {
            items.push((
                Remove,
                SelectItem::new("清理未完成安装的登记和自有文件")
                    .with_badge(Badge::Warn("残留清理".into())),
            ));
        } else if discovered || !matches!(self.panel, Ok(None)) {
            items.push((
                Remove,
                SelectItem::new("卸载组件").with_summary("卸载指定插件、单组件或全部卸载"),
            ));
        }
        items.push((Exit, SelectItem::new("退出")));
        items.into_iter().unzip()
    }
}

impl Menu {
    fn overview(&mut self, default_service: &Service) -> Overview {
        // 每轮重新发现；读取失败既不是首装，也不能继续使用上一轮的登记。
        if self.discovered {
            self.installation = Installation::new(default_service.clone());
            self.discovered = false;
        }
        let agent = platform::discover().and_then(|service| {
            let Some(service) = service else {
                return Ok(None);
            };
            self.installation = Installation::new(service);
            self.discovered = true;
            self.installation.files.record()
        });
        Overview {
            agent,
            panel: panel::inspect(),
            agent_pending: self.installation_pending(),
            panel_pending: panel::recovery_pending(),
        }
    }

    fn installation_pending(&self) -> Result<bool> {
        Ok(self.discovered
            && (self.installation.files.transaction()?.is_some()
                || crate::package_updater::has_pending(&self.installation.service)?))
    }

    fn run(mut self) -> Result<()> {
        let default_service = self.installation.service.clone();
        let mut management = false;
        loop {
            let overview = self.overview(&default_service);
            if !management && overview.first_install(self.discovered) {
                self.render_first_install_header();
                let items = [
                    SelectItem::new("从同目录离线包开始安装")
                        .with_badge(Badge::Ok("推荐".into()))
                        .with_summary("全新安装可选单机、多节点或自定义；已有数据沿用维护流程"),
                    SelectItem::new("高级设置")
                        .with_summary("安装前修改 Agent 安装目录、监听端口或传输协议"),
                    SelectItem::new("进入管理菜单"),
                    SelectItem::new("退出"),
                ];
                println!();
                let result = match select(&self.theme, "安装向导主菜单", &items, 0, false)? {
                    Some(0) => self.update(None),
                    Some(1) => self.component_advanced(false, false),
                    Some(2) => {
                        management = true;
                        continue;
                    }
                    _ => return Ok(()),
                };
                if let Err(error) = result {
                    self.theme.error(format!("操作未完成：{error:#}"));
                }
                continue;
            }

            self.render_management_dashboard(&overview);
            let has_panel = !matches!(overview.panel, Ok(None));
            let has_agent = self.discovered && !matches!(overview.agent, Ok(None));
            let (actions, items) = overview.management_items(self.discovered);
            println!();
            let Some(choice) = select(&self.theme, "管理菜单", &items, 0, false)? else {
                return Ok(());
            };
            let result = match actions[choice] {
                ManageAction::Exit => return Ok(()),
                ManageAction::Status => self.component_status(&overview),
                ManageAction::RecoverAgent => self.installation.recover().and_then(|()| {
                    ensure!(
                        !self.installation_pending()?,
                        "Agent 仍有未完成事务，请核对后重试"
                    );
                    self.theme.success("Agent 事务已收尾。");
                    Ok(())
                }),
                ManageAction::RecoverPanel => panel::recover().and_then(|()| {
                    ensure!(
                        !panel::recovery_pending()?,
                        "面板仍有未完成事务，请核对后重试"
                    );
                    self.theme.success("面板事务已收尾。");
                    Ok(())
                }),
                ManageAction::Power | ManageAction::Runtime if !has_agent && !has_panel => {
                    Err(anyhow::anyhow!("没有可确认的组件，请核对安装登记后重试"))
                }
                ManageAction::Power => self.component_power(has_agent, has_panel),
                ManageAction::PluginManage => self.plugin_menu(),
                ManageAction::PluginReload => self.plugin_operation(true),
                ManageAction::UpdateFromPackage => self.update(None),
                ManageAction::Advanced => self.component_advanced(has_agent, has_panel),
                ManageAction::Credentials => self.reset_local_credentials(has_agent, has_panel),
                ManageAction::Runtime => self.component_runtime(has_agent, has_panel),
                ManageAction::Remove => self.component_remove(has_agent, has_panel),
            };
            if let Err(error) = result {
                self.theme.error(format!("操作未完成：{error:#}"));
            }
        }
    }

    fn render_first_install_header(&self) {
        self.theme
            .banner("GSManager 安装与管理", Some("首次离线安装向导"));
        self.theme
            .kv("离线包目录", visible(&self.source.display().to_string()));
        self.theme.kv(
            "预设 Agent 目录",
            visible(&self.installation.service.root().display().to_string()),
        );
    }

    fn render_management_dashboard(&self, overview: &Overview) {
        self.theme
            .banner("GSManager 管理中心", Some("统一安装与管理模式"));

        // 1. 面板地址与运行状态
        self.theme.section("面板信息 (Panel)");
        match &overview.panel {
            Err(error) => self
                .theme
                .warn(format!("无法读取面板安装状态：{error:#}。请核对后重试。")),
            Ok(Some(info)) => {
                let state_display = match &info.state {
                    PanelState::Running { pid } => format!(
                        "{}  {}",
                        self.theme.green_bold("● 运行中"),
                        self.theme
                            .muted(format!("v{} · PID {pid}", visible(&info.version)))
                    ),
                    PanelState::Unready { pid, reason } => format!(
                        "{}  {}",
                        self.theme.yellow_bold("▲ 启动未就绪"),
                        self.theme.yellow(format!(
                            "v{} · PID {pid}（{}）",
                            visible(&info.version),
                            visible(reason)
                        ))
                    ),
                    PanelState::Stopped => format!(
                        "{}  {}",
                        self.theme.yellow("○ 已停止"),
                        self.theme.muted(format!("v{}", visible(&info.version)))
                    ),
                    PanelState::Broken(err) => format!(
                        "{}  {}",
                        self.theme.red_bold("× 状态异常"),
                        self.theme
                            .red(format!("v{}（{}）", visible(&info.version), visible(err)))
                    ),
                };
                self.theme.kv("运行状态", state_display);

                if let Some(net) = &info.network {
                    self.panel_addresses(net);
                    self.theme.kv(
                        "面板监听绑定",
                        format!(
                            "{}  {}",
                            net.listen,
                            self.theme.muted(format!("({})", panel_mode(net)))
                        ),
                    );
                } else if let Some(err) = &info.network_error {
                    self.theme.kv("面板访问地址", self.theme.red(visible(err)));
                }
                self.theme
                    .kv("面板受管目录", visible(&info.root.display().to_string()));
            }
            Ok(None) => {
                self.theme
                    .kv("运行状态", self.theme.muted("未找到面板安装记录"));
            }
        }

        // 2. Agent 地址与状态 + 3. Agent 凭证相关信息
        self.theme.section("Agent 节点与凭证信息");
        match &overview.agent {
            Err(error) => self.theme.warn(format!(
                "无法读取 Agent 安装状态：{error:#}。请核对后重试。"
            )),
            Ok(Some(record)) => {
                let status_res = self.installation.service.status();
                let is_running = status_res.as_ref().is_ok_and(install::running);
                let status_display = match &status_res {
                    Ok(status) => {
                        let text = visible(&install::status_text(status));
                        let colored = match status {
                            Status::Running { .. } => self.theme.green_bold(format!("● {text}")),
                            Status::Stopped => self.theme.yellow(format!("○ {text}")),
                            Status::Starting | Status::Stopping => {
                                self.theme.yellow_bold(format!("▲ {text}"))
                            }
                            Status::Missing | Status::Failed(_) => {
                                self.theme.red_bold(format!("× {text}"))
                            }
                        };
                        format!(
                            "{colored}  {}",
                            self.theme
                                .muted(format!("v{}", visible(&record.agent.version)))
                        )
                    }
                    Err(err) => self.theme.red(format!("无法确认托管状态：{err:#}")),
                };

                self.theme.kv("运行状态", status_display);
                self.theme.kv(
                    "安装目录",
                    visible(&self.installation.service.root().display().to_string()),
                );
                self.theme.kv(
                    "管理监听绑定",
                    format!(
                        "{}  {}",
                        self.installation.service.listen(),
                        self.theme.muted(format!(
                            "({})",
                            self.installation.service.transport().label()
                        ))
                    ),
                );

                let configured_endpoint = self
                    .installation
                    .service
                    .advertise()
                    .map(visible)
                    .unwrap_or_else(|| {
                        let mut addr = self.installation.service.listen();
                        if addr.ip().is_unspecified() {
                            addr.set_ip(if addr.is_ipv4() {
                                Ipv4Addr::LOCALHOST.into()
                            } else {
                                std::net::Ipv6Addr::LOCALHOST.into()
                            });
                        }
                        format!(
                            "{}://{addr}/",
                            self.installation.service.transport().scheme()
                        )
                    });

                if is_running {
                    match self.installation.access_details() {
                        Ok((health, access)) => {
                            self.theme.kv(
                                "Agent 接入地址",
                                self.theme.cyan_bold(visible(&access.endpoint)),
                            );
                            self.theme.kv(
                                "节点 ID",
                                format!(
                                    "{}  {}",
                                    self.theme.bold(visible(&health.node_id)),
                                    self.theme
                                        .muted(format!("(启动标识 {})", visible(&health.boot_id)))
                                ),
                            );
                            let token_display = if self.theme.terminal {
                                self.theme.yellow_bold(visible(&access.token))
                            } else {
                                self.theme.muted("[非交互终端已自动隐藏令牌]")
                            };
                            self.theme.kv("节点连接令牌", token_display);
                            let fp_display = match &access.fingerprint {
                                Some(fp) => self.theme.cyan(visible(fp)),
                                None => self.theme.muted("无（当前为 HTTP 明文模式）"),
                            };
                            self.theme.kv("TLS 证书指纹", fp_display);
                            println!(
                                "  {}",
                                self.theme.muted(
                                    "提示：上方凭证可用于在面板接入本节点，请妥善保管令牌，勿在公开场合泄露。"
                                )
                            );
                        }
                        Err(err) => {
                            self.theme.kv(
                                "Agent 接入地址",
                                format!(
                                    "{}  {}",
                                    self.theme.cyan(&configured_endpoint),
                                    self.theme.muted("(配置地址)")
                                ),
                            );
                            self.theme.kv(
                                "节点凭证状态",
                                self.theme.yellow(format!(
                                    "暂无法读取运行态接入凭证：{}",
                                    visible(&format!("{err:#}"))
                                )),
                            );
                        }
                    }
                } else {
                    match self.installation.cached_access() {
                        Ok(access) => {
                            self.theme.kv(
                                "Agent 接入地址",
                                format!(
                                    "{}  {}",
                                    self.theme.cyan_bold(visible(&access.endpoint)),
                                    self.theme.muted("(缓存接入信息，Agent 当前未运行)")
                                ),
                            );
                            let token = if self.theme.terminal {
                                self.theme.yellow_bold(visible(&access.token))
                            } else {
                                self.theme.muted("[非交互终端已自动隐藏令牌]")
                            };
                            self.theme.kv("节点连接令牌", token);
                            self.theme.kv(
                                "TLS 证书指纹",
                                access.fingerprint.as_deref().map_or_else(
                                    || self.theme.muted("无（当前为 HTTP 明文模式）"),
                                    |fp| self.theme.cyan(visible(fp)),
                                ),
                            );
                            self.theme.kv("节点凭证状态", self.theme.muted("Agent 当前未运行；以上为本机最近保存的接入信息，节点健康状态需启动后核验"));
                        }
                        Err(error) => {
                            self.theme.kv(
                                "Agent 接入地址",
                                format!(
                                    "{}  {}",
                                    self.theme.cyan(&configured_endpoint),
                                    self.theme.muted("(配置地址，当前未运行)")
                                ),
                            );
                            self.theme.kv(
                                "节点凭证状态",
                                self.theme.yellow(format!(
                                    "无法读取缓存接入信息：{}",
                                    visible(&format!("{error:#}"))
                                )),
                            );
                        }
                    }
                }
            }
            Ok(None) => {
                if self.discovered {
                    self.theme.kv(
                        "运行状态",
                        self.theme
                            .yellow("检测到未完成安装的残留登记（可在菜单中清理或继续安装）"),
                    );
                } else {
                    self.theme
                        .kv("运行状态", self.theme.muted("未找到 Agent 安装登记"));
                }
            }
        }
        for (name, pending) in [
            ("Agent", &overview.agent_pending),
            ("面板", &overview.panel_pending),
        ] {
            match pending {
                Ok(true) => self.theme.warn(format!(
                    "{name} 有未完成事务，建议选择「恢复或收尾未完成事务（{name}）」。"
                )),
                Err(error) => self
                    .theme
                    .warn(format!("无法读取 {name} 事务：{error:#}。请核对后重试。")),
                Ok(false) => (),
            }
        }
    }

    fn component_runtime(&self, agent: bool, has_panel: bool) -> Result<()> {
        #[cfg(windows)]
        {
            let items = [
                SelectItem::new("Windows 防火墙")
                    .with_summary("按当前监听应用或撤销入站规则，不重启服务"),
                SelectItem::new("其他运行环境与部署策略"),
                SelectItem::new("返回主菜单"),
            ];
            match select(&self.theme, "更新运行环境", &items, 0, true)? {
                Some(0) => return self.firewall_runtime(agent, has_panel),
                Some(1) => (),
                _ => return Ok(()),
            }
        }
        match (agent, has_panel) {
            (true, true) => {
                let mut items = vec![
                    SelectItem::new("Agent 节点运行环境")
                        .with_summary("更新节点宿主权限、资源委派或远程更新执行器"),
                    SelectItem::new("面板网页升级运行环境")
                        .with_summary("同步受管面板服务、构建内置所有者身份和面板更新执行器"),
                ];
                if self.deployment.unsigned || self.deployment.standard {
                    items.push(SelectItem::new("分别应用 Agent 和面板两项部署策略"));
                }
                items.push(SelectItem::new("返回主菜单"));
                match select(&self.theme, "选择要更新运行环境的组件", &items, 0, true)?
                {
                    Some(0) => self.update_runtime(),
                    Some(1) => self.update_panel_runtime(),
                    Some(2) if self.deployment.unsigned || self.deployment.standard => {
                        self.update_runtime()?;
                        self.update_panel_runtime()
                            .context("面板环境尚未完成；已成功写入的 Agent 锁不会回退")
                    }
                    _ => Ok(()),
                }
            }
            (false, true) => self.update_panel_runtime(),
            _ => self.update_runtime(),
        }
    }

    #[cfg(windows)]
    fn firewall_runtime(&self, agent: bool, has_panel: bool) -> Result<()> {
        use platform::firewall;
        let mut choices = Vec::new();
        if has_panel {
            choices.push((
                PolicyTarget::Panel,
                "面板",
                platform::panel::root()?,
                panel::network()?.listen,
            ));
        }
        let service = &self.installation.service;
        if agent {
            choices.push((
                PolicyTarget::Agent,
                "Agent",
                service.root().to_owned(),
                service.listen(),
            ));
        }
        let mut items = Vec::new();
        for (_, name, _, addr) in &choices {
            let effect = if firewall::inbound(*addr) {
                "仅放通此程序的 TCP 监听"
            } else {
                "回环，清除旧规则"
            };
            items.push(SelectItem::new(format!("应用{name}监听规则：{addr}")).with_summary(effect));
            items.push(SelectItem::new(format!("撤销{name}受管规则")));
        }
        items.push(SelectItem::new("返回"));
        let Some(index) = select(&self.theme, "Windows 防火墙", &items, 0, true)? else {
            return Ok(());
        };
        let Some((target, name, root, addr)) = choices.get(index / 2) else {
            return Ok(());
        };
        let listen = (index % 2 == 0 && firewall::inbound(*addr)).then_some(*addr);
        self.theme.info("仅管理本部署规则，不开关防火墙，不重启组件；放通只适用于已开启并允许本地入站的配置文件。可能请求 UAC。");
        self.theme
            .kv("目标目录", visible(&root.display().to_string()));
        let prompt = match listen {
            Some(addr) => format!("确认按{name}的 TCP 监听 {addr} 应用入站规则？"),
            None => format!("确认撤销{name}的受管入站规则？"),
        };
        if !confirm(&self.theme, &prompt, false)? {
            return Ok(());
        }
        let _lock = platform::installation_lock()?;
        match target {
            PolicyTarget::Agent => {
                ensure!(
                    platform::discover()?.as_ref() == Some(service),
                    "Agent 登记已变化，请重新核对"
                );
                self.installation.no_pending()?;
                let record = self.installation.need_record()?;
                if listen.is_some() {
                    self.installation
                        .files
                        .verify_build(crate::state::AGENT, &record.agent)?;
                }
            }
            PolicyTarget::Panel => {
                ensure!(
                    !panel::recovery_pending()?
                        && panel::network()?.listen == *addr
                        && platform::panel::root()? == *root,
                    "面板登记已变化或存在未完成事务，请重新核对"
                );
                let record = panel::record()?.context("面板已移除，请重新核对")?;
                if listen.is_some() {
                    crate::state::verify_digest(
                        &root.join(crate::state::executable(panel::ID)),
                        &record.build.digest,
                    )?;
                }
            }
        }
        firewall::reconcile(*target, root, listen, false).context(firewall::RETRY)
    }

    fn update_panel_runtime(&self) -> Result<()> {
        if self.deployment.unsigned {
            self.theme
                .warn("将为所选面板部署永久禁用未签名插件安装；此入口没有解锁操作。");
        }
        if self.deployment.standard {
            self.theme.warn("将为所选面板启用持久的标准部署；运行中的面板会重启，已停止的面板保持停止。以后只允许可信完整离线覆盖。");
        }
        if !confirm(
            &self.theme,
            "确认应用所选面板运行环境和部署策略？运行中的面板会同步开机自启。",
            false,
        )? {
            return Ok(());
        }
        #[cfg(target_os = "linux")]
        let restart = self.deployment.standard
            || confirm(
                &self.theme,
                "是否重启正在运行的面板，以接入新的受管服务环境？已停止的面板不会启动。",
                false,
            )?;
        #[cfg(windows)]
        let restart = false;
        panel::refresh_runtime(self.deployment, restart)
    }

    fn agent_signing_runtime(&self) -> Result<()> {
        let root = self.installation.service.root();
        let current = crate::archive::policy::PluginPolicy::read(root)?;
        if self.deployment.unsigned {
            self.theme
                .warn("将为所选 Agent 部署永久禁用未签名插件安装；现有运行不受影响。");
            if confirm(&self.theme, "确认写入该 Agent 的不可逆部署锁？", false)? {
                let _lock = platform::installation_lock()?;
                self.installation
                    .verify_signing_agent(&self.installation.files.binary(crate::state::AGENT))?;
                plugin_policy::lock(PolicyTarget::Agent, root)?;
            }
            return Ok(());
        }
        if current.locked {
            self.theme
                .info("由于环境安全因素，此节点已禁用未签名插件安装。");
            return Ok(());
        }
        let enabled = !current.allow_unsigned();
        if enabled {
            crate::archive::policy::require_plugin_mode(&self.installation.service.state())?;
        }
        let confirmation = if enabled {
            self.theme.warn("普通插件以节点运行账号权限执行。开启后无法区分从未签名与被剥离签名，且不会逐包确认。必须等待至少 10 秒后主动确认。");
            let challenge = EnableConfirmation::begin()?;
            challenge.wait();
            term::discard_pending_input()?;
            if !confirm(&self.theme, "确认允许未签名普通插件？", false)? {
                return Ok(());
            }
            Some(challenge.approve()?)
        } else {
            if !confirm(&self.theme, "立即关闭未签名普通插件例外？", false)? {
                return Ok(());
            }
            None
        };
        let _lock = platform::installation_lock()?;
        self.installation
            .verify_signing_agent(&self.installation.files.binary(crate::state::AGENT))?;
        plugin_policy::set_agent_exception(root, enabled, confirmation)
    }

    fn panel_addresses(&self, network: &panel::Network) {
        self.theme
            .kv("面板直连地址", self.theme.cyan_bold(network.url()));
        if let Some(origin) = &network.public_origin {
            self.theme.kv("面板外部访问地址", visible(origin));
        }
    }

    fn ask_public_origin(&self, network: &mut panel::Network) -> Result<bool> {
        self.theme.info("CDN 或反向代理改写 Host 时，填写浏览器访问面板的协议、主机和可选端口，如 https://panel.example.com。只填一个地址，不带路径、参数、账号或通配符。");
        let prompt = if network.public_origin.is_some() {
            "面板外部访问地址（回车保持，输入 - 清除）："
        } else {
            "面板外部访问地址（可选，回车不设置）："
        };
        let Some(input) = ask_input(&self.theme, prompt)? else {
            return Ok(false);
        };
        set_public_origin(network, input);
        Ok(true)
    }

    fn component_advanced(&mut self, agent: bool, has_panel: bool) -> Result<()> {
        if !has_panel {
            return self.advanced(!agent);
        }
        let items = vec![
            SelectItem::new("Agent 高级设置")
                .with_summary("配置 Agent 网络监听、HTTPS 证书、查看日志或调试客户端"),
            SelectItem::new("面板监听与 HTTPS 设置")
                .with_summary("修改监听、HTTPS 证书或 CDN / 反向代理的外部访问地址"),
            SelectItem::new("返回主菜单"),
        ];
        match select(&self.theme, "选择高级设置目标", &items, 0, true)? {
            Some(0) => return self.advanced(!agent),
            Some(1) => {}
            _ => return Ok(()),
        }

        let current = panel::network()?;
        let mut next = current.clone();
        self.theme.section("面板监听与 HTTPS 设置");
        self.theme.kv("当前监听地址", current.listen);
        self.theme.kv("当前传输模式", panel_mode(&current));
        self.panel_addresses(&current);

        let Some(bind) = ask_input(
            &self.theme,
            &format!("新的面板监听地址 [回车保持 {}]：", next.listen),
        )?
        else {
            return Ok(());
        };
        if !bind.is_empty() {
            next.listen = bind
                .parse()
                .context("请填写有效的 IP 与端口，例如 127.0.0.1:2080")?;
        }

        let mode_items = vec![
            SelectItem::new("保持当前传输模式"),
            SelectItem::new("HTTP（本机或内网明文监听）"),
            SelectItem::new("反向代理终止 HTTPS（浏览器用 HTTPS，CDN 或代理用 HTTP 回源）"),
            SelectItem::new("面板原生 HTTPS（指定服务器证书与私钥绝对路径）"),
            SelectItem::new("取消并返回"),
        ];
        match select(&self.theme, "选择面板传输模式", &mode_items, 0, true)? {
            Some(0) => {}
            Some(1) => {
                next.external_https = false;
                next.tls_cert = None;
                next.tls_key = None;
            }
            Some(2) => {
                next.external_https = true;
                next.tls_cert = None;
                next.tls_key = None;
            }
            Some(3) => {
                let Some(cert) = ask_input(&self.theme, "证书文件绝对路径（直接回车取消）：")?
                    .filter(|v| !v.is_empty())
                else {
                    return Ok(());
                };
                let Some(key) = ask_input(&self.theme, "私钥文件绝对路径（直接回车取消）：")?
                    .filter(|v| !v.is_empty())
                else {
                    return Ok(());
                };
                next.tls_cert = Some(cert.into());
                next.tls_key = Some(key.into());
                next.external_https = false;
            }
            _ => return Ok(()),
        }

        if !self.ask_public_origin(&mut next)? {
            return Ok(());
        }
        self.theme.kv("将使用的监听地址", next.listen);
        self.theme.kv("将使用的传输模式", panel_mode(&next));
        self.theme.kv(
            "面板外部访问地址",
            visible(next.public_origin.as_deref().unwrap_or("未设置")),
        );
        if next.tls_cert.is_none() && !next.listen.ip().is_loopback() {
            self.theme.warn(
                "面板本机 HTTP 监听会明文传递凭据和数据；仅建议在可信网络或已部署加密反向代理时使用。",
            );
        }
        #[cfg(windows)]
        if current.listen != next.listen {
            self.theme.info(FIREWALL_SYNC);
        }
        if confirm(
            &self.theme,
            "确认应用面板网络设置？（原先运行中的面板将自动重启）",
            false,
        )? {
            panel::reconfigure(&current, next)?;
            self.theme.success("面板网络设置已生效。");
        }
        Ok(())
    }

    fn reset_local_credentials(&self, agent: bool, has_panel: bool) -> Result<()> {
        let mut actions = Vec::new();
        let mut items = Vec::new();
        if agent {
            actions.push("token");
            items.push(
                SelectItem::new("轮换 Agent 连接令牌")
                    .with_summary("保留节点编号与 TLS 证书；运行中的 Agent 将重启验证"),
            );
            actions.push("tls");
            items.push(SelectItem::new("重新签发 Agent TLS 证书").with_summary(
                if self.installation.service.uses_external_tls() {
                    "当前使用外部 PEM 证书；请由证书签发方续签后到高级设置导入"
                } else {
                    "保留节点编号与连接令牌；重启后需更新面板指纹及浏览器信任"
                },
            ));
        }
        if has_panel {
            actions.push("panel");
            items.push(
                SelectItem::new("重置面板管理员密码")
                    .with_summary("交由已校验的面板命令交互选择管理员并输入新密码"),
            );
        }
        items.push(SelectItem::new("返回"));
        let Some(choice) = select(&self.theme, "选择凭据恢复操作", &items, 0, true)? else {
            return Ok(());
        };
        match actions.get(choice).copied() {
            Some("token") => {
                if !confirm(
                    &self.theme,
                    "将轮换节点令牌；已登记客户端需更新令牌。继续？",
                    false,
                )? {
                    return Ok(());
                }
                self.installation.rotate_token()?;
                self.theme.success(
                    "Agent 连接令牌已轮换。请在上方接入信息查看新令牌，并更新面板中原节点的连接凭据；未自动改动面板登记。",
                );
            }
            Some("tls") => {
                if self.installation.service.uses_external_tls() {
                    self.theme.warn("Agent 当前配置使用外部 PEM 证书，无法由本机重签替代外部 CA。请续签原证书后到「高级设置」导入新证书对。");
                    return Ok(());
                }
                if !confirm(
                    &self.theme,
                    "重新生成 Agent 自签 TLS 证书？HTTPS 客户端需更新指纹，浏览器可能需重新信任新证书。",
                    false,
                )? {
                    return Ok(());
                }
                self.installation.resign_tls()?;
                self.theme.success("Agent 自签 TLS 证书已重新签发；请查看新指纹并更新面板原节点及浏览器信任。连接令牌与节点编号保持不变。");
            }
            Some("panel") => {
                panel::reset_admin_password()?;
                self.theme.info("面板本机密码恢复命令已正常结束；请按面板提示确认处理结果。取消操作不会修改密码。");
            }
            _ => (),
        }
        Ok(())
    }

    fn component_power(&self, agent: bool, has_panel: bool) -> Result<()> {
        if !has_panel {
            return self.power();
        }
        if agent {
            let items = vec![
                SelectItem::new("管理 Agent 节点服务")
                    .with_summary("启动、重启或停止 Agent 及其进程"),
                SelectItem::new("管理面板服务").with_summary("启动、停止或重启 Web 管理面板"),
                SelectItem::new("返回主菜单"),
            ];
            match select(&self.theme, "选择要控制的组件", &items, 0, true)? {
                Some(0) => return self.power(),
                Some(1) => {}
                _ => return Ok(()),
            }
        }
        let actions = [
            ("start", "启动面板", "启动受管面板，验证就绪并开启开机自启"),
            ("stop", "停止面板", "停止受管面板并关闭面板开机自启"),
            (
                "restart",
                "重启面板",
                "重启受管面板，验证就绪并开启开机自启",
            ),
        ];
        let mut items: Vec<SelectItem> = actions
            .iter()
            .map(|(_, label, desc)| SelectItem::new(*label).with_summary(*desc))
            .collect();
        items.push(SelectItem::new("返回"));

        let Some(idx) = select(&self.theme, "选择面板运行操作", &items, 0, true)? else {
            return Ok(());
        };
        if idx >= actions.len() {
            return Ok(());
        }
        let (cmd, label, _) = actions[idx];
        if cmd != "start" && !confirm(&self.theme, &format!("确认{label}？"), false)? {
            return Ok(());
        }
        panel::power(cmd)
    }

    fn component_remove(&self, agent: bool, has_panel: bool) -> Result<()> {
        if !has_panel {
            return self.remove(!agent);
        }
        let mut both = false;
        if self.discovered {
            let items = vec![
                SelectItem::new("卸载 Agent 及其配套组件")
                    .with_summary("可选择仅卸单个插件、调试客户端或完整卸载 Agent"),
                SelectItem::new("仅卸载管理面板").with_summary("不影响本机 Agent 与运行中实例"),
                SelectItem::new("两者全部卸载（Agent 与管理面板）")
                    .with_badge(Badge::Warn("彻底移除".into())),
                SelectItem::new("返回主菜单"),
            ];
            match select(&self.theme, "选择要卸载的组件范围", &items, 0, true)? {
                Some(0) => return self.remove(!agent),
                Some(1) => {}
                Some(2) => both = true,
                _ => return Ok(()),
            }
        }
        let data_items = vec![
            SelectItem::new("保留面板数据库与会话数据")
                .with_badge(Badge::Ok("默认推荐".into()))
                .with_summary("后续重装同格式面板可继续使用原有用户与配置"),
            SelectItem::new("彻底删除面板数据库与会话数据")
                .with_badge(Badge::Err("不可恢复".into())),
            SelectItem::new("取消并返回"),
        ];
        let erase = match select(&self.theme, "卸载面板的数据处置方式", &data_items, 0, true)?
        {
            Some(0) => false,
            Some(1) => true,
            _ => return Ok(()),
        };
        let prompt = if both && erase {
            "确认卸载 Agent（含插件和节点凭据）及面板，并彻底删除面板数据库与会话？"
        } else if both {
            "确认卸载 Agent（含插件和节点凭据）及面板（保留面板数据）？"
        } else if erase {
            "确认卸载面板并彻底删除面板数据库与会话（不影响 Agent）？"
        } else {
            "确认卸载面板（保留面板数据，不影响 Agent）？"
        };
        #[cfg(windows)]
        self.theme.info(FIREWALL_REMOVE);
        if confirm(&self.theme, prompt, false)? {
            panel::remove(erase)?;
            if both {
                self.installation
                    .uninstall()
                    .context("面板已单独卸载；Agent 卸载未完成")?;
            }
            self.theme.success("所选卸载操作已完成。");
        }
        Ok(())
    }

    fn update_package_updater(&self) -> Result<()> {
        if !confirm(
            &self.theme,
            "确认部署或更新本机远程更新执行器？运行中的 Agent 会同步开机自启，不会立即重启。",
            false,
        )? {
            return Ok(());
        }
        self.installation.deploy_package_updater()?;
        self.theme.success("远程更新执行器已部署并核验。");
        Ok(())
    }

    #[cfg(target_os = "linux")]
    fn ask_docker_online(&self, install: bool) -> Result<Option<platform::docker::Online>> {
        self.theme.warn("本机管理员在线操作：从锁定提交下载并核验 LinuxMirrors，可能重启 Docker 并中断容器。请先安排停机，操作期间不要并发修改配置。不会关闭防火墙或卸载已有运行环境。");
        let ce = if install {
            self.theme.warn("将从选定的可信 HTTPS 软件源安装最新版 Docker CE 及依赖，并启用系统服务。失败时不会自动卸载已装软件包。");
            let Some(value) = ask_input(
                &self.theme,
                "Docker CE 源（如 download.docker.com 或 mirrors.aliyun.com/docker-ce，回车取消）：",
            )?
            else {
                return Ok(None);
            };
            if value.is_empty() {
                return Ok(None);
            }
            Some(value)
        } else {
            None
        };
        let Some(mirror) = ask_input(
            &self.theme,
            "Docker Hub 加速器域名（HTTPS，可带端口，回车取消）：",
        )?
        else {
            return Ok(None);
        };
        if mirror.is_empty() {
            return Ok(None);
        }
        Ok(Some(platform::docker::Online::new(ce, mirror)?))
    }

    #[cfg(target_os = "linux")]
    fn docker_online(&self, install: bool) -> Result<()> {
        let Some(online) = self.ask_docker_online(install)? else {
            return Ok(());
        };
        if !confirm(
            &self.theme,
            "确认执行以上本机联网操作并核验 Engine？",
            false,
        )? {
            return Ok(());
        }
        self.installation.maintain_docker(&online)
    }

    fn update_runtime(&self) -> Result<()> {
        if self.deployment.standard {
            self.theme.warn("将为所选 Agent 启用持久的标准部署；以后只允许可信完整离线覆盖，不停止当前游戏或插件。");
            if !confirm(&self.theme, "确认应用该 Agent 的标准部署？", false)? {
                return Ok(());
            }
            self.installation.apply_standard_mode()?;
            if !self.deployment.unsigned {
                return Ok(());
            }
        }
        if self.deployment.unsigned {
            return self.agent_signing_runtime();
        }
        #[cfg(target_os = "linux")]
        {
            let items = vec![
                SelectItem::new("Docker 运行环境")
                    .with_summary("本机安装 Docker、添加加速器或管理 Agent 的 Docker 组权限"),
                SelectItem::new("文件管理目录授权")
                    .with_summary("设置/更换授权根目录、撤销授权、更新执行器或修复目录访问权限"),
                SelectItem::new("普通进程资源委派")
                    .with_summary("配置与核验普通进程 Runner 的 systemd cgroup v2 资源委派"),
                SelectItem::new("节点远程更新执行器")
                    .with_summary("部署或更新用于包直传热升级的独立更新执行器"),
                SelectItem::new("未签名普通插件例外")
                    .with_summary("查看并修改此节点的例外；只需本机确认，不重启已运行组件"),
                SelectItem::new("返回"),
            ];
            match select(
                &self.theme,
                "选择要维护的 Linux 运行环境项",
                &items,
                0,
                true,
            )? {
                Some(0) => {}
                Some(3) => return self.update_package_updater(),
                Some(4) => return self.agent_signing_runtime(),
                Some(2) => {
                    use crate::platform::NativeDelegationStatus::*;
                    let plan = self.installation.native_delegation_plan()?;
                    self.theme.info(plan.note);
                    self.theme
                        .info("不会停止 Agent、普通进程 Runner 或现有游戏进程。");
                    if !confirm(&self.theme, "确认更新普通进程 Runner 的资源委派？", false)?
                    {
                        return Ok(());
                    }
                    match self.installation.update_native_delegation(plan)? {
                        Unregistered => {
                            self.theme.info("尚未登记普通进程 Runner，无需修改。")
                        }
                        WaitingForIdle => self.theme.warn(
                            "Runner 尚未退出，未撤销现有委派。请让实例停止并等待原 Runner 退出后再重试。",
                        ),
                        NextActivation {
                            enabled: true,
                            runner_active: true,
                        } => self.theme.success(
                            "下次激活的委派配置已核验。当前 Runner 未停止；待实例排空后可热重载「原生进程实例」插件以切换。",
                        ),
                        NextActivation {
                            enabled: true,
                            runner_active: false,
                        } => self.theme.success(
                            "下次激活的委派配置已核验；实际控制器由新 Runner 启动时验证。",
                        ),
                        NextActivation { enabled: false, .. } => {
                            self.theme.success("已核验普通进程 Runner 单元未配置资源委派。")
                        }
                    }
                    return Ok(());
                }
                Some(1) => {
                    let current = self.installation.file_root()?;
                    self.theme.section("Linux 文件管理宿主目录授权");
                    self.theme.kv(
                        "当前授权根",
                        current
                            .as_deref()
                            .map_or_else(|| "未授权".into(), |p| visible(&p.display().to_string())),
                    );
                    let file_items = vec![
                        SelectItem::new("设置或更换授权根目录"),
                        SelectItem::new("撤销授权（停止文件 Worker 并保留业务数据）"),
                        SelectItem::new("从离线包更新现有文件执行器（保留当前授权）"),
                        SelectItem::new("修复当前授权根的目录访问权限"),
                        SelectItem::new("返回"),
                    ];
                    return match select(&self.theme, "选择文件管理授权操作", &file_items, 0, true)?
                    {
                        Some(0) => {
                            if let Some(root) = self.ask_file_root()? {
                                self.installation.configure_files(Some(&root))?;
                                self.theme
                                    .success("授权已生效；尚未启用的插件可前往「管理插件」启用。");
                            }
                            Ok(())
                        }
                        Some(1) => {
                            if confirm(
                                &self.theme,
                                "确认撤销文件管理授权并停止文件 Worker（保留业务数据）？",
                                false,
                            )? {
                                self.installation.configure_files(None)?;
                                self.theme.success("授权已撤销，业务文件已保留。");
                            }
                            Ok(())
                        }
                        Some(2) => {
                            if let Some(package) = self.package()? {
                                self.theme.kv("整包 SHA-256", package.fingerprint());
                                self.theme.info(
                                    "仅短暂中断文件执行器，保留当前授权根和代次，不停止 Agent 或游戏；请先等待文件任务结束。",
                                );
                                if confirm(&self.theme, "确认用所选离线包更新文件执行器？", false)?
                                {
                                    self.installation.update_file_executor(&package)?;
                                    self.theme.success(
                                        "已核验新版执行器及原授权，刷新节点目录能力后即可使用。",
                                    );
                                }
                            }
                            Ok(())
                        }
                        Some(3) => {
                            self.theme.warn("Agent 服务账号及其插件将获得授权根读写和遍历权限，可能访问根内已有数据；不会递归修改文件或属主。操作期间请勿并发修改同一目录 ACL。");
                            if confirm(
                                &self.theme,
                                "确认补齐当前授权根的读写及必要上级遍历权限？（不换根、不重启服务）",
                                false,
                            )? {
                                self.installation.repair_file_traversal()?;
                                self.theme.success(
                                    "已用 Agent 服务身份核验当前授权根的读写和遍历权限；授权根和代次保持不变。",
                                );
                            }
                            Ok(())
                        }
                        _ => Ok(()),
                    };
                }
                _ => return Ok(()),
            }
            let items = [
                SelectItem::new("授权 Agent 访问本机 Docker"),
                SelectItem::new("撤销 Agent 的 Docker 附加组"),
                SelectItem::new("安装 Docker（联网）"),
                SelectItem::new("添加镜像加速器（联网，不升级 Engine）"),
                SelectItem::new("返回"),
            ];
            let grant = match select(&self.theme, "Docker 运行环境", &items, 0, true)? {
                Some(0) => true,
                Some(1) => false,
                Some(2) => return self.docker_online(true),
                Some(3) => return self.docker_online(false),
                _ => return Ok(()),
            };
            let plan = self.installation.runtime_plan(grant)?;
            self.theme.info(plan.note);
            if plan.grants_docker() {
                self.theme.warn(DOCKER_ACCESS_WARNING);
            }
            self.theme.info(
                "仅在服务权限需要变化时短暂重启运行中的 Agent；不会重启 Docker 或停止运行中的容器。",
            );
            if !confirm(&self.theme, "确认更新本节点的 Docker 运行环境？", false)? {
                self.theme.info("已取消，未修改运行环境。");
                return Ok(());
            }
            self.installation.update_runtime(plan)
        }
        #[cfg(not(target_os = "linux"))]
        {
            let items = vec![
                SelectItem::new("部署或更新节点远程更新执行器")
                    .with_summary("支持通过客户端或面板直传离线包更新本节点"),
                SelectItem::new("未签名普通插件例外")
                    .with_summary("此节点的例外；仅提升后的本机安装器交互终端可修改"),
                SelectItem::new("返回"),
            ];
            match select(&self.theme, "更新运行环境", &items, 0, true)? {
                Some(0) => self.update_package_updater(),
                Some(1) => self.agent_signing_runtime(),
                _ => Ok(()),
            }
        }
    }

    fn power(&self) -> Result<()> {
        let items = vec![
            SelectItem::new("启动 Agent")
                .with_summary("启动后台 Agent，验证健康回执并开启开机自启"),
            SelectItem::new("仅重启 Agent")
                .with_summary("重启 Agent 并开启开机自启，不影响独立运行中的游戏、终端或容器"),
            SelectItem::new("停止所有 GSM 进程")
                .with_summary("停止本安装的 Agent、Worker 及空闲 Runner，关闭 Agent 开机自启"),
            SelectItem::new("返回"),
        ];
        match select(&self.theme, "选择 Agent 运行状态操作", &items, 0, true)? {
            Some(0) => {
                let h = self.installation.start(false)?;
                self.theme.success(format!(
                    "Agent 已就绪：{}（启动标识 {}）",
                    visible(&h.agent_version),
                    visible(&h.boot_id)
                ));
            }
            Some(1) => {
                if confirm(&self.theme, "确认仅重启 Agent？", false)? {
                    let h = self.installation.start(true)?;
                    self.theme.success(format!(
                        "Agent 已重启并就绪（启动标识 {}）。",
                        visible(&h.boot_id)
                    ));
                }
            }
            Some(2) => {
                if confirm(
                    &self.theme,
                    "确认停止本安装的 Agent 并关闭其开机自启？（不会停止面板、游戏、Docker 或容器）",
                    false,
                )? {
                    self.installation.stop_all()?;
                    self.theme
                        .success("本安装的 GSM 进程已停止，配置和授权已保留。");
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn remove(&self, first: bool) -> Result<()> {
        let action = if first {
            2usize
        } else {
            let items = vec![
                SelectItem::new("卸载单个插件")
                    .with_summary("选择已装插件移除其版本文件，保留配置"),
                SelectItem::new("仅卸载独立调试客户端")
                    .with_summary("保留 Agent、所有插件及节点身份"),
                SelectItem::new("全部卸载 Agent 组件")
                    .with_badge(Badge::Warn("移除节点".into()))
                    .with_summary("停止后台登记并移除 Agent、插件与节点凭据，保留外部业务数据"),
                SelectItem::new("返回"),
            ];
            let Some(choice) = select(&self.theme, "选择 Agent 卸载范围", &items, 0, true)?
            else {
                return Ok(());
            };
            if choice >= 3 {
                return Ok(());
            }
            choice
        };

        match action {
            0 => self.plugin_operation(false),
            1 => {
                if confirm(
                    &self.theme,
                    "确认仅移除调试客户端程序（保留 Agent、插件和节点身份）？",
                    false,
                )? {
                    self.installation.remove_client()?;
                    self.theme.success("调试客户端已卸载。");
                }
                Ok(())
            }
            2 => {
                self.theme.warn(format!(
                    "将停止并取消后台登记，删除所管理的程序、插件和节点凭据；保留安装根目录、插件配置、历史日志及其他无关文件。请先关闭调试客户端。\n目标目录：{}",
                    visible(&self.installation.service.root().display().to_string())
                ));
                #[cfg(windows)]
                self.theme.info(FIREWALL_REMOVE);
                if confirm(&self.theme, "确认全部卸载 Agent 及其受管组件？", false)? {
                    self.installation.uninstall()?;
                    self.theme.success("Agent 及受管组件已卸载。");
                }
                Ok(())
            }
            _ => Ok(()),
        }
    }

    fn advanced(&mut self, first: bool) -> Result<()> {
        loop {
            self.theme.section("Agent 高级设置");
            self.theme.kv(
                "安装目录",
                visible(&self.installation.service.root().display().to_string()),
            );
            self.theme.kv(
                "管理 gRPC 传输",
                self.installation.service.transport().label(),
            );
            self.theme
                .kv("监听地址", self.installation.service.listen());
            self.theme.kv(
                "显式接入地址",
                self.installation
                    .service
                    .advertise()
                    .unwrap_or("按监听地址自动生成"),
            );
            if self.installation.service.transport() == Transport::Plaintext {
                self.theme.warn(PLAINTEXT_WARNING);
            }

            enum AdvAction {
                RootDir,
                Network,
                AccessInfo,
                ClientCommand,
                RunClient,
                Logs,
                Back,
            }

            let mut actions = Vec::new();
            let mut items = Vec::new();

            if first && !self.discovered {
                actions.push(AdvAction::RootDir);
                items.push(
                    SelectItem::new("设置安装目录（仅首装前可用）")
                        .with_summary("指定自定义绝对安装路径"),
                );
            }
            actions.push(AdvAction::Network);
            items.push(
                SelectItem::new("网络与传输设置")
                    .with_summary("配置 HTTPS / HTTP 明文、绑定 IP、端口、接入地址与 TLS 证书"),
            );

            if !first {
                actions.push(AdvAction::AccessInfo);
                items.push(
                    SelectItem::new("查看节点完整接入凭证 JSON")
                        .with_summary("导出用于面板或调试客户端导入的原始接入信息"),
                );
                actions.push(AdvAction::ClientCommand);
                items.push(SelectItem::new("查看独立调试客户端启动命令"));
                actions.push(AdvAction::RunClient);
                items.push(SelectItem::new("前台启动独立调试客户端"));
                actions.push(AdvAction::Logs);
                items.push(SelectItem::new("查看 Agent 运行日志"));
            }

            actions.push(AdvAction::Back);
            items.push(SelectItem::new("返回上级菜单"));

            println!();
            let Some(choice) = select(&self.theme, "选择 Agent 高级设置项", &items, 0, true)?
            else {
                return Ok(());
            };

            match actions[choice] {
                AdvAction::Back => return Ok(()),
                AdvAction::RootDir => {
                    ensure!(
                        first && !self.discovered,
                        "已有托管登记；不支持在线搬迁安装目录"
                    );
                    let Some(path) = ask_input(
                        &self.theme,
                        "输入绝对安装目录（不加引号，直接回车保持当前目录）：",
                    )?
                    else {
                        continue;
                    };
                    if path.is_empty() {
                        continue;
                    }
                    let path = PathBuf::from(path);
                    ensure!(path.is_absolute(), "安装目录必须是绝对路径");
                    self.installation = Installation::new(Service::new(
                        &path,
                        self.installation.service.listen(),
                        self.installation.service.advertise(),
                        self.installation.service.transport(),
                    )?);
                    self.theme.success("预设安装目录已更新。");
                }
                AdvAction::Network => {
                    self.network(first)?;
                }
                AdvAction::AccessInfo => {
                    let (health, access) = self.installation.access_details()?;
                    let mut rows = vec![
                        ("节点 ID".into(), health.node_id),
                        ("启动标识".into(), health.boot_id),
                        ("接入地址".into(), access.endpoint),
                        (
                            "连接令牌".into(),
                            if self.theme.terminal {
                                access.token
                            } else {
                                "[非交互终端已隐藏]".into()
                            },
                        ),
                        (
                            "TLS 证书指纹".into(),
                            access
                                .fingerprint
                                .unwrap_or_else(|| "无（HTTP 明文）".into()),
                        ),
                    ];
                    if self.theme.terminal {
                        rows.push(("原始 JSON".into(), self.installation.access()?));
                    }
                    println!();
                    self.theme.warn("接入信息包含节点管理令牌，请勿公开分享。");
                    print_detail_box(&self.theme, "Agent 节点接入信息与凭证", &rows);
                    wait_back(&self.theme, "返回高级设置")?;
                }
                AdvAction::ClientCommand => {
                    self.client_hint();
                    wait_back(&self.theme, "返回高级设置")?;
                }
                AdvAction::RunClient => {
                    ensure!(
                        self.theme.terminal,
                        "请在交互终端中启动客户端，或先查看启动命令"
                    );
                    self.theme
                        .info("请用浏览器打开调试客户端随后输出的本机 HTTP 地址。");
                    self.installation.run_client(|| {
                        let _ = ask_input(&self.theme, "按回车键停止调试客户端并返回设置菜单：")?;
                        Ok(())
                    })?;
                }
                AdvAction::Logs => {
                    self.theme.section("Agent 最近运行日志");
                    println!("{}", visible_multiline(&self.installation.service.logs()?));
                    wait_back(&self.theme, "返回高级设置")?;
                }
            }
        }
    }

    fn network(&mut self, first: bool) -> Result<()> {
        let service = &self.installation.service;
        let current = service.listen();
        let current_transport = service.transport();

        let transport_items = vec![
            SelectItem::new(format!("保持当前传输（{}）", current_transport.label())),
            SelectItem::new("HTTPS（TLS 加密，默认推荐）"),
            SelectItem::new("HTTP（明文直连，仅限可信内网或加密隧道）"),
            SelectItem::new("返回"),
        ];
        let transport_code = match select(
            &self.theme,
            "选择管理 gRPC 与文件传输协议",
            &transport_items,
            0,
            true,
        )? {
            Some(0) => "",
            Some(1) => "1",
            Some(2) => "2",
            _ => "0",
        };
        let Some(transport) = select_transport(transport_code, current_transport)? else {
            return Ok(());
        };
        if transport == Transport::Plaintext {
            self.theme.warn(PLAINTEXT_WARNING);
        }

        let Some(ip) = ask_input(
            &self.theme,
            &format!("绑定 IP [回车保持 {}]：", current.ip()),
        )?
        else {
            return Ok(());
        };
        let ip: IpAddr = if ip.is_empty() {
            current.ip()
        } else {
            ip.parse().context("请输入有效的 IPv4 或 IPv6 地址")?
        };

        let Some(port) = ask_input(
            &self.theme,
            &format!("监听端口 [回车保持 {}]：", current.port()),
        )?
        else {
            return Ok(());
        };
        let port = if port.is_empty() {
            current.port()
        } else {
            port.parse().context("端口必须在 1 到 65535 之间")?
        };

        let scheme = transport.scheme();
        let current_adv = service.advertise();
        let owned_adv: String;
        let advertise: Option<&str> = if ip.is_unspecified() && current_adv.is_none() {
            let Some(addr) = ask_input(
                &self.theme,
                &format!(
                    "监听所有网卡须填写客户端可达的接入地址（如 {scheme}://主机或IP:{port}）："
                ),
            )?
            else {
                return Ok(());
            };
            if addr.is_empty() {
                return Ok(());
            }
            owned_adv = addr;
            Some(owned_adv.as_str())
        } else {
            let adv_items = vec![
                SelectItem::new(format!(
                    "保持当前设置（{}）",
                    current_adv.unwrap_or("按监听地址自动生成")
                )),
                SelectItem::new(format!("填写显式接入地址（{scheme}://...）")),
                SelectItem::new("清空显式地址，改为按监听地址自动生成"),
                SelectItem::new("取消并返回"),
            ];
            match select(&self.theme, "节点接入地址配置方式", &adv_items, 0, true)? {
                Some(0) => current_adv,
                Some(1) => {
                    let Some(addr) = ask_input(
                        &self.theme,
                        &format!("请输入显式接入地址（要求 {scheme}://主机名:端口）："),
                    )?
                    else {
                        return Ok(());
                    };
                    if addr.is_empty() {
                        return Ok(());
                    }
                    owned_adv = addr;
                    Some(owned_adv.as_str())
                }
                Some(2) => None,
                _ => return Ok(()),
            }
        };

        let listen = SocketAddr::new(ip, port);
        let mut next = service.with_network(listen, advertise, transport)?;

        if transport.is_https() {
            self.theme.info(
                "浏览器文件直传须信任实际 HTTPS 证书。Linux 需确保专用 Agent 账户可读取证书与私钥，请勿放开整棵目录权限。",
            );
            let cert_items = vec![
                SelectItem::new("保持当前 HTTPS 证书设置"),
                SelectItem::new("指定自定义服务器证书与私钥 PEM 路径"),
                SelectItem::new("恢复使用节点自签证书"),
                SelectItem::new("取消并返回"),
            ];
            match select(&self.theme, "HTTPS 证书配置", &cert_items, 0, true)? {
                Some(0) => {}
                Some(1) => {
                    let Some(cert) =
                        ask_input(&self.theme, "服务器证书 PEM 绝对路径（回车取消）：")?
                            .filter(|s| !s.is_empty())
                    else {
                        return Ok(());
                    };
                    let Some(key) = ask_input(&self.theme, "对应私钥 PEM 绝对路径（回车取消）：")?
                        .filter(|s| !s.is_empty())
                    else {
                        return Ok(());
                    };
                    next = next.with_https_files(Some((cert.into(), key.into())))?;
                }
                Some(2) => {
                    next = next.with_https_files(None)?;
                }
                _ => return Ok(()),
            }
        }

        if &next == service {
            self.theme.info("网络设置未发生变化，无需重启 Agent。");
            return Ok(());
        }
        if !ip.is_loopback() {
            self.theme.warn(
                "非回环绑定允许网络可达的客户端发起连接（节点仍强制校验令牌）；请按需配置防火墙并保管好令牌。",
            );
        }
        self.theme.info(format!(
            "待应用配置：传输 {}，监听 {listen}，接入地址 {}。",
            transport.label(),
            advertise.unwrap_or("按监听地址自动生成")
        ));

        if first {
            ensure!(!self.discovered, "请先清理未完成安装，再修改高级设置");
            self.installation = Installation::new(next);
            self.theme.success("网络设置已选定，将在确认安装后生效。");
        } else {
            self.theme.warn(
                "网络设置不支持热重载：应用后，运行中的 Agent 将重启一次并断开当前连接；已停止状态保持停止。",
            );
            #[cfg(windows)]
            if next.listen() != current {
                self.theme.info(FIREWALL_SYNC);
            }
            if !confirm(&self.theme, "确认保存并应用新的网络设置？", false)? {
                self.theme.info("已取消，未修改设置。");
                return Ok(());
            }
            self.installation = self.installation.reconfigure(next)?;
            self.theme
                .success("网络设置已保存生效，请使用新的接入地址连接。");
        }
        Ok(())
    }

    pub(super) fn client_hint(&self) {
        match self.installation.client_command() {
            Ok((exe, _)) => {
                self.theme.info(
                    "可在「高级设置」中直接前台启动调试客户端，也可在普通终端使用以下命令启动并按提示粘贴节点接入信息：",
                );
                let exe = exe.display().to_string();
                if cfg!(windows) {
                    println!(
                        "  {}",
                        self.theme.cyan(format!(
                            "PowerShell: & '{}' --enter-node",
                            visible(&exe.replace('\'', "''"))
                        ))
                    );
                } else {
                    println!(
                        "  {}",
                        self.theme.cyan(format!(
                            "Shell: '{}' --enter-node",
                            visible(&exe.replace('\'', "'\\''"))
                        ))
                    );
                }
            }
            Err(error) => self.theme.info(format!("调试客户端：{error:#}")),
        }
    }
}

fn select_transport(input: &str, current: Transport) -> Result<Option<Transport>> {
    match input {
        "" => Ok(Some(current)),
        "0" => Ok(None),
        "1" => Ok(Some(Transport::Https)),
        "2" => Ok(Some(Transport::Plaintext)),
        _ => bail!("无效的管理传输选择"),
    }
}

pub(super) fn should_register_local_node(
    agent_selected: bool,
    panel_selected: bool,
    agent_installed: bool,
    panel_installed: bool,
) -> bool {
    agent_selected && panel_selected && (!agent_installed || !panel_installed)
}

pub(super) fn redact_registration_secrets(text: &str, secrets: &[&str]) -> String {
    let mut safe = text.to_owned();
    for secret in secrets.iter().copied().filter(|secret| !secret.is_empty()) {
        safe = safe.replace(secret, "[已隐藏]");
    }
    safe.chars().take(4096).collect()
}

#[cfg(test)]
fn parse_selection(
    input: &str,
    allowed: &BTreeSet<String>,
    defaults: &BTreeSet<String>,
) -> Result<BTreeSet<String>> {
    match input {
        "*" => Ok(allowed.clone()),
        "" => Ok(defaults.clone()),
        "-" => Ok(BTreeSet::new()),
        _ => {
            let mut ids = BTreeSet::new();
            for raw in input.split(',') {
                let id = raw.trim();
                ensure!(allowed.contains(id), "离线包未提供可选组件 {}", visible(id));
                ensure!(ids.insert(id.to_owned()), "重复选择 {}", visible(id));
            }
            Ok(ids)
        }
    }
}

fn panel_mode(network: &panel::Network) -> &'static str {
    if network.tls_cert.is_some() {
        "原生 HTTPS"
    } else if network.external_https {
        "HTTP（反向代理终止 HTTPS）"
    } else {
        "HTTP"
    }
}

fn set_public_origin(network: &mut panel::Network, input: String) {
    match input.as_str() {
        "" => (),
        "-" => network.public_origin = None,
        _ => network.public_origin = Some(input),
    }
}

pub(super) fn compatibility_choice(
    manifest: &Manifest,
    current: Option<&str>,
    bundled: Option<&str>,
) -> (bool, Option<String>) {
    let check = |version| manifest.compatibility(OS, ARCH, version, 1);
    if current.is_some_and(|v| check(v).is_ok()) {
        return (true, None);
    }
    if let Some(version) = bundled.filter(|v| check(v).is_ok()) {
        return (
            true,
            Some(format!(
                "需同时勾选包内兼容的 Agent {version}；不会自动补装。"
            )),
        );
    }
    let mut reasons = Vec::new();
    for (label, version) in [("已装", current), ("包内", bundled)] {
        if let Some(version) = version
            && let Err(reason) = check(version)
        {
            reasons.push(format!("{label}框架 {version}：{reason}"));
        }
    }
    if reasons.is_empty() {
        reasons.push("没有已装或可同时选择的 Agent".into());
    }
    (false, Some(format!("不可选：{}", reasons.join("；"))))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::{AGENT, Build};

    fn empty_overview() -> Overview {
        Overview {
            agent: Ok(None),
            panel: Ok(None),
            agent_pending: Ok(false),
            panel_pending: Ok(false),
        }
    }

    #[test]
    fn only_confirmed_empty_state_defaults_to_first_install() {
        assert!(empty_overview().first_install(false));
        assert!(!empty_overview().first_install(true));
        for overview in [
            Overview {
                agent: Err(anyhow::anyhow!("Agent 登记不可读")),
                ..empty_overview()
            },
            Overview {
                panel: Err(anyhow::anyhow!("面板记录损坏")),
                ..empty_overview()
            },
            Overview {
                agent_pending: Err(anyhow::anyhow!("交接记录损坏")),
                ..empty_overview()
            },
            Overview {
                panel_pending: Ok(true),
                ..empty_overview()
            },
        ] {
            assert!(!overview.first_install(false));
            let (actions, items) = overview.management_items(false);
            assert!(actions.contains(&ManageAction::Runtime));
            assert!(actions.contains(&ManageAction::UpdateFromPackage));
            assert!(items.iter().all(|item| item.enabled));
        }
    }

    #[test]
    fn interrupted_updates_keep_recovery_and_regular_actions_together() {
        let overview = Overview {
            panel: Ok(Some(PanelOverview {
                version: "1".into(),
                digest: "a".repeat(64),
                root: PathBuf::new(),
                network: None,
                network_error: None,
                state: PanelState::Broken("面板 systemd 尚未同步".into()),
            })),
            ..empty_overview()
        };
        assert!(!overview.first_install(false));
        assert!(
            overview
                .management_items(false)
                .0
                .contains(&ManageAction::Runtime)
        );
        let overview = Overview {
            agent_pending: Err(anyhow::anyhow!("Agent 事务读取失败")),
            panel_pending: Ok(true),
            ..overview
        };
        let (actions, items) = overview.management_items(true);
        assert_eq!(actions.first(), Some(&ManageAction::Status));
        for action in [
            ManageAction::RecoverPanel,
            ManageAction::RecoverAgent,
            ManageAction::Runtime,
            ManageAction::Power,
            ManageAction::Remove,
            ManageAction::Exit,
        ] {
            let index = actions
                .iter()
                .position(|candidate| *candidate == action)
                .unwrap();
            assert!(items[index].enabled);
        }
    }

    #[test]
    fn panel_public_origin_can_be_set_kept_replaced_and_cleared() {
        let mut network = panel::Network::default();
        set_public_origin(&mut network, String::new());
        assert_eq!(network.public_origin, None);
        for origin in [
            "http://panel.example.com:8080",
            "https://panel.example.com/",
        ] {
            set_public_origin(&mut network, origin.into());
            set_public_origin(&mut network, String::new());
            assert_eq!(network.public_origin.as_deref(), Some(origin));
        }
        set_public_origin(&mut network, "-".into());
        assert_eq!(network, panel::Network::default());
    }

    #[test]
    fn network_menu_never_selects_plaintext_by_default_but_keeps_a_saved_choice() -> Result<()> {
        use Transport::{Https, Plaintext};
        assert_eq!(select_transport("", Transport::default())?, Some(Https));
        assert_eq!(select_transport("2", Https)?, Some(Plaintext));
        assert_eq!(select_transport("", Plaintext)?, Some(Plaintext));
        assert_eq!(select_transport("1", Plaintext)?, Some(Https));
        assert_eq!(select_transport("0", Https)?, None);
        assert!(select_transport("http://node.internal", Https).is_err());
        Ok(())
    }

    #[test]
    fn candidate_requires_explicitly_selecting_a_compatible_framework() {
        let manifest = Manifest {
            plugin_id: "future.plugin".into(),
            version: "0.1.0".into(),
            os: OS.into(),
            arch: ARCH.into(),
            entry: "worker".into(),
            ipc_major: 1,
            agent_version_requirement: Some(">=0.3.0, <0.4.0".into()),
            ..Manifest::default()
        };
        let (allowed, reason) = compatibility_choice(&manifest, Some("0.2.0"), Some("0.4.0"));
        assert!(!allowed);
        let reason = reason.unwrap();
        for expect in ["0.2.0", "0.4.0", ">=0.3.0"] {
            assert!(reason.contains(expect));
        }
        let (allowed, reason) = compatibility_choice(&manifest, Some("0.2.0"), Some("0.3.0"));
        assert!(allowed && reason.unwrap().contains("同时勾选"));
        assert_eq!(
            compatibility_choice(&manifest, Some("0.3.0"), Some("0.4.0")),
            (true, None)
        );
    }

    #[test]
    fn install_defaults_allow_explicit_opt_in_but_update_default_changes_nothing() -> Result<()> {
        let defaults = BTreeSet::from([AGENT.into(), "legacy.plugin".into()]);
        let mut allowed = defaults.clone();
        allowed.insert("network.egress".into());
        let update_defaults = BTreeSet::new();
        assert_eq!(parse_selection("", &allowed, &defaults)?, defaults);
        assert_eq!(parse_selection("*", &allowed, &defaults)?, allowed);
        assert_eq!(
            parse_selection("gsm-agent,network.egress", &allowed, &defaults)?,
            BTreeSet::from([AGENT.into(), "network.egress".into()])
        );
        assert!(parse_selection("", &allowed, &update_defaults)?.is_empty());
        assert!(parse_selection("-", &allowed, &defaults)?.is_empty());
        assert_eq!(
            parse_selection("network.egress", &allowed, &update_defaults)?.len(),
            1
        );
        assert!(parse_selection("unknown", &allowed, &update_defaults).is_err());
        Ok(())
    }

    #[test]
    fn local_registration_requires_both_components_and_a_first_install() {
        assert!(should_register_local_node(true, true, true, false));
        assert!(should_register_local_node(true, true, false, true));
        assert!(!should_register_local_node(true, true, true, true));
        assert!(!should_register_local_node(true, false, false, false));
        assert!(!should_register_local_node(false, true, false, false));
    }

    #[test]
    fn registration_diagnostics_redact_credentials_and_limit_output() {
        let safe = redact_registration_secrets(
            "失败 token=secret endpoint=https://node fingerprint=abcdef",
            &["secret", "https://node", "abcdef"],
        );
        assert!(!safe.contains("secret"));
        assert!(!safe.contains("https://node"));
        assert!(!safe.contains("abcdef"));
        assert_eq!(
            redact_registration_secrets(&"x".repeat(5000), &[]).len(),
            4096
        );
    }

    #[test]
    fn release_plugins_default_enabled_except_examples_and_keep_privilege_gates() -> Result<()> {
        let manifest: serde_json::Value =
            serde_json::from_str(include_str!("../../../plugins/build-manifest.json"))?;
        let plugins = manifest["plugins"].as_array().context("缺少插件清单")?;
        for plugin in plugins {
            let id = plugin["id"].as_str().context("插件缺少 ID")?;
            let enabled = plugin["defaultEnabled"].as_bool();
            if id.starts_with("demo.") || id == install::FILE_PLUGIN {
                assert_eq!(enabled, Some(false), "{id}");
            } else {
                assert_eq!(enabled, Some(true), "{id}");
            }
            match id {
                id if id.starts_with("demo.") => {
                    assert_eq!(plugin["defaultSelected"].as_bool(), Some(false), "{id}");
                }
                "network.egress" | install::FILE_PLUGIN => {
                    assert!(plugin["defaultSelected"].as_bool().unwrap_or(true), "{id}");
                }
                _ => {}
            }
        }
        Ok(())
    }

    #[test]
    fn concise_plugin_labels_only_expose_name_and_description_while_details_preserve_all_fields() {
        let manifest = Manifest {
            plugin_id: "file.manager".into(),
            version: "0.2.0".into(),
            name: Some("节点文件管理".into()),
            description: Some("管理节点文件并向其他插件提供文件能力。".into()),
            os: "linux".into(),
            arch: "x86_64".into(),
            entry: "worker".into(),
            ipc_major: 1,
            agent_version_requirement: Some(">=0.7.0".into()),
            ..Manifest::default()
        };
        assert_eq!(
            plugins::plugin_name("file.manager", Some(&manifest)),
            "节点文件管理"
        );
        assert_eq!(
            plugins::plugin_desc(Some(&manifest), "默认说明"),
            "管理节点文件并向其他插件提供文件能力。"
        );

        let installed = install::Plugin {
            plugin_id: "file.manager".into(),
            plugin_version: "0.2.0".into(),
            digest: "f".repeat(64),
            generation: Some(2),
            worker_generation: Some(3),
            ready: true,
            enabled: true,
            manifest: Some(manifest),
            stopping_generations: vec![1],
            uninstall_pending: false,
            custom_reload: true,
            config_path: None,
            problem: None,
        };
        let details = plugins::installed_plugin_details(&installed);
        assert!(
            details
                .iter()
                .any(|(k, v)| k == "插件名称" && v == "节点文件管理")
        );
        assert!(
            details
                .iter()
                .any(|(k, v)| k == "插件 ID" && v == "file.manager")
        );
        assert!(details.iter().any(|(k, v)| k == "当前代次" && v == "#3"));
        assert!(
            details
                .iter()
                .any(|(k, v)| k == "未确认退出代次" && v == "#1")
        );
        assert!(
            details
                .iter()
                .any(|(k, v)| k == "要求 Agent 版本" && v == ">=0.7.0")
        );
        let _ = Build {
            version: "0.8.0".into(),
            digest: "a".repeat(64),
        };
    }

    #[test]
    fn cjk_clip_never_exceeds_display_column_budget() {
        let theme = Theme::plain();
        assert!(!theme.color);
        let text = "管理节点文件并向其他插件提供文件能力；Linux 仅访问由安装入口授权的目录。";
        let clipped = term::clip_plain(text, 24);
        assert!(term::display_width(&clipped) <= 24);
        assert!(clipped.ends_with("..."));
    }
}
