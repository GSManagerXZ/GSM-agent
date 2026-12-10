use crate::{
    archive::{self, Package},
    install::{self, Installation},
    panel, panel_updater,
    platform::{self, Service},
    state::{self, AGENT, CLIENT},
    transport::Transport,
};
use anyhow::{Context, Result, bail, ensure};
use gsm_plugin_manifest::Manifest;
use std::{
    collections::{BTreeMap, BTreeSet},
    env::consts::{ARCH, OS},
    io::{self, IsTerminal, Write},
    net::{IpAddr, Ipv4Addr, SocketAddr},
    path::{Path, PathBuf},
};

const DEFAULT_PORT: u16 = 4941;
#[cfg(target_os = "linux")]
const DOCKER_ACCESS_WARNING: &str =
    "访问 rootful Docker Engine 通常等同于宿主管理权限；仅在信任此节点所有管理客户端时授权。";
const PLAINTEXT_WARNING: &str = "明文不加密节点令牌、管理请求、响应或浏览器文件传输，也无法验证节点身份。仅建议在可信内网或加密隧道内使用；不建议用于公网或不可信网络。";

struct Menu {
    source: PathBuf,
    installation: Installation,
    discovered: bool,
    terminal: bool,
    color: bool,
}

pub fn run(source: &Path) -> Result<()> {
    let discovered = platform::discover()?;
    let managed = discovered.is_some();
    let service = match discovered {
        Some(service) => service,
        None => Service::new(
            &platform::default_root()?,
            (Ipv4Addr::LOCALHOST, DEFAULT_PORT).into(),
            None,
            Transport::default(),
        )?,
    };
    let terminal = io::stdin().is_terminal() && io::stdout().is_terminal();
    let color = terminal
        && std::env::var_os("NO_COLOR").is_none()
        && std::env::var_os("TERM").as_deref() != Some(std::ffi::OsStr::new("dumb"))
        && terminal_color();
    Menu {
        source: source.to_owned(),
        installation: Installation::new(service),
        discovered: managed,
        terminal,
        color,
    }
    .run()
}

impl Menu {
    fn run(mut self) -> Result<()> {
        loop {
            let agent_pending = self.discovered
                && (self.installation.files.transaction()?.is_some()
                    || crate::package_updater::has_pending(&self.installation.service)?);
            let panel_pending = panel::recovery_pending()?;
            let pending = agent_pending || panel_pending;
            let has_panel = panel::record()?.is_some();
            let has_agent = self.discovered && self.installation.files.record()?.is_some();
            let first = !has_agent && !has_panel;
            let title = if first {
                "GSManager 离线安装"
            } else {
                "GSManager 管理"
            };
            if self.color {
                println!("\n\x1b[1;36m{title}\x1b[0m");
            } else {
                println!("\n{title}");
            }
            println!(
                "安装位置：{}",
                visible(&self.installation.service.root().display().to_string())
            );
            if self.discovered {
                match self.installation.service.status() {
                    Ok(status) => println!("Agent：{}", visible(&install::status_text(&status))),
                    Err(error) => eprintln!("无法确认托管状态：{}", visible(&format!("{error:#}"))),
                }
            }
            if pending {
                println!("检测到上次未收尾的安装/更新。先恢复再继续。\n8. 恢复或收尾\n0. 退出");
            } else if first {
                println!("4. 从同目录离线包安装\n7. 高级设置\n0. 退出");
                if self.discovered {
                    println!("6. 清理未完成安装的登记和自有文件");
                }
            } else {
                println!(
                    "1. 查看状态与版本        2. 启动 / 停止 / 重启\n4. 从离线包安装 / 更新    6. 卸载组件\n7. 高级设置              9. 更新运行环境\n0. 退出"
                );
                if has_agent {
                    println!("3. 重载插件  5. 管理插件");
                }
            }
            println!(
                "面板：{}",
                if has_panel {
                    "已安装"
                } else {
                    "未安装（由同目录离线包提供）"
                }
            );
            let prompt = if first && !pending {
                "选择 [回车安装，0 退出]："
            } else {
                "选择："
            };
            let Some(input) = ask(prompt)? else {
                return Ok(());
            };
            let result = match input.as_str() {
                "0" => return Ok(()),
                "8" if pending => (|| {
                    if agent_pending {
                        self.installation.recover()?;
                    }
                    if panel_pending {
                        panel::recover()?;
                    }
                    println!("恢复已完成；请核对当前状态。");
                    Ok(())
                })(),
                _ if pending => {
                    println!("请先选择 8 恢复，或选择 0 退出。");
                    continue;
                }
                "" if first => self.update(None),
                "4" => self.update(None),
                "1" if !first => self.component_status(has_agent, has_panel),
                "2" if !first => self.component_power(has_agent, has_panel),
                "3" if has_agent => self.plugin_operation(true),
                "5" if has_agent => self.plugin_menu(),
                "6" if self.discovered || has_panel => self.component_remove(has_agent, has_panel),
                "7" => self.component_advanced(has_agent, has_panel),
                "9" if !first => self.component_runtime(has_agent, has_panel),
                _ => {
                    println!("无效选择。");
                    continue;
                }
            };
            if let Err(error) = result {
                eprintln!("操作未完成：{}", visible(&format!("{error:#}")));
            }
            // 首装失败也可能留下平台登记，不能把它当作任意未受管目录。
            if let Some(service) = platform::discover()? {
                self.installation = Installation::new(service);
                self.discovered = true;
            } else {
                self.discovered = false;
            }
        }
    }

    fn component_runtime(&self, agent: bool, has_panel: bool) -> Result<()> {
        match (agent, has_panel) {
            (true, true) => match ask("1. Agent  2. 面板  0. 返回：")?.as_deref() {
                Some("1") => self.update_runtime(),
                Some("2") => self.update_panel_runtime(),
                Some("0" | "") | None => Ok(()),
                _ => bail!("无效的组件选择"),
            },
            (false, true) => self.update_panel_runtime(),
            _ => self.update_runtime(),
        }
    }

    fn update_panel_runtime(&self) -> Result<()> {
        let Some(input) =
            ask("面板网页升级信任：填写 64 位小写十六进制发行公钥（回车保留，- 撤销，0 返回）：")?
        else {
            return Ok(());
        };
        let change = match input.as_str() {
            "0" => return Ok(()),
            "" => None,
            "-" => Some(None),
            key => {
                panel_updater::parse_key(key)?;
                Some(Some(key))
            }
        };
        if !confirmed("部署面板网页更新执行器并应用以上信任设置？[y/N]：")? {
            return Ok(());
        }
        let restart = confirmed(
            "已运行的旧安装首次补接需重启一次。现在重启运行中的面板？（已停止面板不启动）[y/N]：",
        )?;
        panel::refresh_runtime(change, restart)
    }

    fn component_advanced(&mut self, agent: bool, has_panel: bool) -> Result<()> {
        if !has_panel {
            return self.advanced(!agent);
        }
        match ask("1. Agent 高级设置  2. 面板监听与 HTTPS  0. 返回：")?.as_deref() {
            Some("1") => return self.advanced(!agent),
            Some("2") => (),
            Some("0" | "") | None => return Ok(()),
            _ => bail!("无效的组件选择"),
        }
        let mut next = panel::network()?;
        let Some(bind) = ask(&format!(
            "面板监听地址 [{}]（回车保持，- 返回）：",
            next.listen
        ))?
        else {
            return Ok(());
        };
        if bind == "-" {
            return Ok(());
        }
        if !bind.is_empty() {
            next.listen = bind
                .parse()
                .context("请填写 IP 与端口，例如 127.0.0.1:2080")?;
        }
        match ask("1. HTTP  2. 反向代理终止 HTTPS  3. 面板原生 HTTPS  回车保持当前  0. 返回：")?
            .as_deref()
        {
            Some("1") => {
                next.external_https = false;
                next.tls_cert = None;
                next.tls_key = None;
            }
            Some("2") => {
                next.external_https = true;
                next.tls_cert = None;
                next.tls_key = None;
            }
            Some("3") => {
                let Some(cert) = ask("证书绝对路径（回车返回）：")?.filter(|v| !v.is_empty())
                else {
                    return Ok(());
                };
                let Some(key) = ask("私钥绝对路径（回车返回）：")?.filter(|v| !v.is_empty())
                else {
                    return Ok(());
                };
                next.tls_cert = Some(cert.into());
                next.tls_key = Some(key.into());
                next.external_https = false;
            }
            Some("") => (),
            Some("0") | None => return Ok(()),
            _ => bail!("无效的面板传输设置"),
        }
        if next.tls_cert.is_none() && !next.listen.ip().is_loopback() {
            println!(
                "面板本机 HTTP 监听会明文传递凭据和数据；仅在可信网络或已部署加密代理时使用。"
            );
        }
        if confirmed("应用面板网络设置？原先运行的面板会重新启动。[y/N]：")?
        {
            panel::reconfigure(next)?;
        }
        Ok(())
    }

    fn component_status(&self, agent: bool, has_panel: bool) -> Result<()> {
        if has_panel {
            panel::status()?;
        }
        if agent {
            self.status()?;
        }
        Ok(())
    }

    fn component_power(&self, agent: bool, has_panel: bool) -> Result<()> {
        if !has_panel {
            return self.power();
        }
        if agent {
            match ask("1. Agent  2. 面板  0. 返回：")?.as_deref() {
                Some("1") => return self.power(),
                Some("2") => (),
                Some("0" | "") | None => return Ok(()),
                _ => bail!("无效的组件选择"),
            }
        }
        let action = match ask("面板：1. 启动  2. 停止  3. 重启  0. 返回：")?.as_deref()
        {
            Some("1") => "start",
            Some("2") => "stop",
            Some("3") => "restart",
            Some("0" | "") | None => return Ok(()),
            _ => bail!("无效的启停操作"),
        };
        panel::power(action)
    }

    fn component_remove(&self, agent: bool, has_panel: bool) -> Result<()> {
        if !has_panel {
            return self.remove(!agent);
        }
        let mut both = false;
        if self.discovered {
            match ask("1. Agent 与其配套组件  2. 面板  3. 两者全部卸载  0. 返回：")?.as_deref()
            {
                Some("1") => return self.remove(!agent),
                Some("2") => (),
                Some("3") => both = true,
                Some("0" | "") | None => return Ok(()),
                _ => bail!("无效的组件选择"),
            }
        }
        let erase = match ask("卸载面板：1. 保留数据（默认）  2. 删除面板数据  0. 返回：")?
            .as_deref()
        {
            Some("1" | "") => false,
            Some("2") => true,
            Some("0") | None => return Ok(()),
            _ => bail!("无效的卸载操作"),
        };
        let prompt = if both && erase {
            "确认卸载 Agent（含插件和节点凭据）及面板，并删除面板数据库与会话？[y/N]："
        } else if both {
            "确认卸载 Agent（含插件和节点凭据）及面板，保留面板数据？[y/N]："
        } else if erase {
            "确认卸载面板并删除面板数据库与会话，不影响 Agent？[y/N]："
        } else {
            "确认卸载面板，保留数据，不影响 Agent？[y/N]："
        };
        if confirmed(prompt)? {
            panel::remove(erase)?;
            if both {
                self.installation
                    .uninstall()
                    .context("面板已单独卸载；Agent 卸载未完成")?;
            }
        }
        Ok(())
    }

    fn package(&self) -> Result<Option<Package>> {
        let discovery = archive::discover_all(&self.source)?;
        for (path, reason) in discovery.rejected {
            eprintln!(
                "未采用 {}：{}",
                visible(&path.display().to_string()),
                visible(&reason)
            );
        }
        if discovery.packages.is_empty() {
            println!(
                "未发现可用的本平台离线包。请将包放到 {}；不联网下载。",
                visible(&self.source.display().to_string())
            );
            return Ok(None);
        }
        for (index, package) in discovery.packages.iter().enumerate() {
            print!(
                "{}. {} [{}/{}{}]：",
                index + 1,
                visible(&package.path().display().to_string()),
                visible(&package.manifest().os),
                visible(&package.manifest().arch),
                if package.check_target(OS, ARCH).is_ok() {
                    ""
                } else {
                    "，非本机目标，仅查看"
                }
            );
            for component in &package.manifest().components {
                print!(
                    " {}@{}",
                    visible(&component.id),
                    visible(&component.version)
                );
            }
            println!();
        }
        if discovery.packages.len() == 1 {
            return Ok(discovery.packages.into_iter().next());
        }
        let Some(input) = ask("输入包编号（回车或 0 返回）：")? else {
            return Ok(None);
        };
        if input.is_empty() || input == "0" {
            return Ok(None);
        }
        let index: usize = input.parse().context("请输入有效的包编号")?;
        let position = index.checked_sub(1).context("包编号从 1 开始")?;
        Ok(Some(
            discovery
                .packages
                .into_iter()
                .nth(position)
                .context("未知包编号")?,
        ))
    }

    fn update(&mut self, only_plugins: Option<()>) -> Result<()> {
        let Some(package) = self.package()? else {
            return Ok(());
        };
        println!(
            "已选离线包：{}",
            visible(&package.path().display().to_string())
        );
        println!("整包 SHA-256：{}", package.fingerprint());
        let missing_agent = self.discovered
            && self.installation.files.record()?.is_some()
            && !state::regular(&self.installation.files.binary(AGENT))?;
        let bundle_has_agent_components = package
            .manifest()
            .components
            .iter()
            .any(|c| c.id != panel::ID);
        let mut agent_unknown = false;
        let (record, plugins) = if missing_agent {
            println!("Agent 程序缺失；请先用原包单独选择 gsm-agent 修复，节点状态将保留。");
            (self.installation.files.record()?, Default::default())
        } else if self.discovered && bundle_has_agent_components {
            match self.installation.overview() {
                Ok(overview) => overview,
                Err(error)
                    if package
                        .manifest()
                        .components
                        .iter()
                        .any(|c| c.id == panel::ID) =>
                {
                    agent_unknown = true;
                    eprintln!(
                        "此时无法核对 Agent 安装，Agent 选项不可用；仍可管理面板：{}",
                        visible(&format!("{error:#}"))
                    );
                    (self.installation.files.record()?, Default::default())
                }
                Err(error) => return Err(error),
            }
        } else {
            (None, Default::default())
        };
        let missing_client = record.as_ref().is_some_and(|r| r.client.is_some())
            && !state::regular(&self.installation.files.binary(CLIENT))?;
        let panel_record = panel::record()?;
        let agent_first = record.is_none();
        let first = agent_first && panel_record.is_none();
        let mut listed: Vec<_> = package
            .manifest()
            .components
            .iter()
            .filter(|c| only_plugins.is_none() || c.kind == "plugin")
            .collect();
        listed.sort_by(|a, b| a.id.cmp(&b.id));
        let bundled_framework = package
            .manifest()
            .components
            .iter()
            .find(|c| c.id == AGENT && only_plugins.is_none())
            .map(|c| c.version.as_str());
        let current_framework = record.as_ref().map(|r| r.agent.version.as_str());
        let platform_issue = package.check_target(OS, ARCH).err();
        let mut eligible = BTreeSet::new();
        let mut defaults = BTreeSet::new();
        let mut plugin_manifests = BTreeMap::new();
        for component in &listed {
            let title = visible(&component.id);
            if !matches!(
                component.kind.as_str(),
                "agent" | "devClient" | "plugin" | "panel"
            ) {
                println!("{title}：此组件未提供安装业务。");
                continue;
            }
            if agent_unknown && component.id != panel::ID {
                println!("{title}：当前 Agent 状态未能确认，不可选");
                continue;
            }
            let mut selectable = platform_issue.is_none();
            if let Some(reason) = &platform_issue {
                println!("{title}：不可选，{}", visible(&reason.to_string()));
            }
            if component.kind == "plugin" {
                match package.plugin_manifest(&component.id) {
                    Ok(manifest) => {
                        println!("{title}：");
                        print_manifest(&manifest);
                        if platform_issue.is_some()
                            && manifest
                                .supported_targets
                                .iter()
                                .any(|t| t.os == OS && t.arch == ARCH)
                        {
                            println!("  此插件支持本机，但此包没有 {OS}/{ARCH} 构建。");
                        }
                        if platform_issue.is_none() {
                            let (allowed, reason) = compatibility_choice(
                                &manifest,
                                current_framework,
                                bundled_framework,
                            );
                            selectable = allowed;
                            if let Some(reason) = reason {
                                println!("  {}", visible(&reason));
                            }
                        }
                        if !plugins.contains_key(&component.id)
                            && manifest.default_enabled == Some(false)
                        {
                            println!("  首次安装后保持禁用，不启动 Worker。");
                        }
                        plugin_manifests.insert(component.id.clone(), manifest);
                    }
                    Err(reason) => {
                        println!(
                            "{title}：插件清单校验失败，不可选：{}",
                            visible(&format!("{reason:#}"))
                        );
                        continue;
                    }
                }
            }
            if selectable {
                eligible.insert(component.id.clone());
                if first && component.default_selected() {
                    defaults.insert(component.id.clone());
                } else if first {
                    println!("  首装默认不选；可输入组件 ID 或 * 显式选装。");
                }
            }
            let candidate = install::component_build(component)?;
            let old = if component.kind == "panel" {
                panel_record.as_ref().map(|p| p.build.clone())
            } else {
                install::installed_build(record.as_ref(), &plugins, &component.id)
            };
            let missing = (component.id == AGENT && missing_agent)
                || (component.id == CLIENT && missing_client);
            let suffix = match &old {
                Some(build) if missing && build == &candidate => "程序缺失，可单独选择修复",
                Some(_) if missing => "程序缺失，先用原包修复",
                Some(build) if build == &candidate => "已是此版本",
                Some(build) if build.version == candidate.version => "同版本、不同构建",
                Some(_) => "可选择切换",
                None => "可选择安装",
            };
            let suffix = if selectable { suffix } else { "不可选" };
            println!(
                "{title}：已装 {} → 包内 {}；{suffix}",
                old.as_ref().map_or("未安装", |b| b.version.as_str()),
                visible(&candidate.version)
            );
            println!("  SHA-256：{}", candidate.digest);
            if let Some(old) = old.filter(|build| build.digest != candidate.digest) {
                println!("  已装摘要：{}", old.digest);
            }
            if !component.dependencies.is_empty() {
                let deps: Vec<_> = component
                    .dependencies
                    .iter()
                    .map(|dep| match dep.ipc_major {
                        Some(major) => format!("{}（IPC {major}）", visible(&dep.id)),
                        None => visible(&dep.id),
                    })
                    .collect();
                println!("  依赖：{}", deps.join("，"));
            }
        }
        if eligible.is_empty() {
            println!("此包没有可选组件；未作修改。");
            return Ok(());
        }
        let Some(input) = ask(if first {
            "选择组件 ID（逗号分隔；回车采用默认项；* 全选；- 返回）："
        } else {
            "选择组件 ID（逗号分隔；* 全选；回车或 - 返回）："
        })?
        else {
            return Ok(());
        };
        let ids = parse_selection(&input, &eligible, &defaults)?;
        if ids.is_empty() {
            println!("未选择组件，未作修改。");
            return Ok(());
        }
        let selected: Vec<_> = listed
            .into_iter()
            .filter(|c| ids.contains(&c.id) && c.id != panel::ID)
            .collect();
        if !selected.is_empty() {
            install::validate_dependencies(&selected, record.as_ref())?;
        }
        let target_framework = if ids.contains(AGENT) {
            bundled_framework
        } else {
            current_framework
        };
        for id in &ids {
            if let Some(manifest) = plugin_manifests.get(id) {
                let target_framework = target_framework.context("未选择 Agent 且没有已装框架")?;
                manifest
                    .compatibility(OS, ARCH, target_framework, 1)
                    .with_context(|| format!("{id} 与选定的 Agent {target_framework} 不兼容"))?;
            }
        }
        println!(
            "选中：{}",
            ids.iter().cloned().collect::<Vec<_>>().join("，")
        );
        if ids.contains(panel::ID) {
            println!(
                "将应用面板组件，受管位置：{}；监听：{}。未选择的组件不会改变。",
                platform::panel::root()?.display(),
                panel::LISTEN
            );
        }
        if agent_first && ids.contains(AGENT) {
            println!(
                "将安装到 {}，管理 gRPC 使用 {}，监听 {}，安装成功后启动并验证节点。",
                visible(&self.installation.service.root().display().to_string()),
                self.installation.service.transport().label(),
                self.installation.service.listen()
            );
            if self.installation.service.transport() == Transport::Plaintext {
                println!("{PLAINTEXT_WARNING}");
            }
        } else if !selected.is_empty() {
            println!(
                "仅应用所选变化；运行中的插件单独热换，框架变化才重启一次，原来停止则保持停止。关闭正在使用待更新程序的调试客户端。"
            );
        }
        #[cfg(target_os = "linux")]
        let enable_docker = if ids.contains(install::DOCKER_PLUGIN)
            && !plugins.contains_key(install::DOCKER_PLUGIN)
        {
            if agent_first {
                println!("{DOCKER_ACCESS_WARNING}");
                confirmed("启用 Docker 插件并确认可配置默认 Engine 组权限？[y/N]：")?
            } else {
                let existing_access = self
                    .installation
                    .service
                    .plan_runtime(true)
                    .and_then(|plan| {
                        if !plan.grants_docker() || !self.installation.service.resync_runtime()? {
                            return Ok(false);
                        }
                        self.installation.service.check_runtime(plan, true)
                    })
                    .unwrap_or(false);
                if existing_access {
                    true
                } else {
                    println!(
                        "无法核实 Agent 已有默认 Docker Engine 组权限；插件将保持禁用，不会在此事务中授予权限。可在菜单 9 更新运行环境后，再从菜单 5 启用插件。"
                    );
                    false
                }
            }
        } else {
            false
        };
        #[cfg(not(target_os = "linux"))]
        let enable_docker = false;
        #[cfg(target_os = "linux")]
        let file_root = if agent_first
            && ids.contains(install::FILE_PLUGIN)
            && !plugins.contains_key(install::FILE_PLUGIN)
        {
            self.ask_file_root()?
        } else {
            None
        };
        #[cfg(target_os = "linux")]
        if !agent_first
            && ids.contains(install::FILE_PLUGIN)
            && !plugins.contains_key(install::FILE_PLUGIN)
        {
            println!(
                "存量 Agent 的文件授权不在插件安装事务中更改；新装 file.manager 保持禁用。请用菜单 9 设置文件管理授权，授权后再从菜单 5 启用插件。"
            );
        }
        #[cfg(not(target_os = "linux"))]
        let file_root: Option<PathBuf> = None;
        println!("只确认你信任来源的离线包；摘要不是发行方签名。");
        if !confirmed("确认应用？[y/N]：")? {
            println!("已取消，未修改安装。");
            return Ok(());
        }
        let _lock = platform::installation_lock()?;
        let agent_previously_installed = self.installation.files.record()?.is_some();
        let panel_previously_installed = panel::record()?.is_some();
        let register_after_commit = should_register_local_node(
            ids.contains(AGENT),
            ids.contains(panel::ID),
            agent_previously_installed,
            panel_previously_installed,
        );
        let mut stage_ids: Vec<_> = ids.iter().map(String::as_str).collect();
        #[cfg(target_os = "linux")]
        if ids.contains(install::FILE_PLUGIN) {
            stage_ids.push("gsm-file-executor");
        }
        #[cfg(windows)]
        let _ = &mut stage_ids;
        let staged = package
            .stage(&stage_ids)
            .context("选中载荷校验失败，未应用任何组件")?;
        let mut agent_ids = ids.clone();
        let panel_changed = agent_ids.remove(panel::ID);
        if panel_changed {
            let component = package
                .manifest()
                .components
                .iter()
                .find(|c| c.id == panel::ID)
                .context("缺少面板组件")?;
            panel::apply_locked(
                panel::candidate(component)?,
                &staged.path().join(&component.path),
            )?;
        }
        if !agent_ids.is_empty() {
            self.installation
                .apply_staged_locked(
                    package.manifest(),
                    &staged,
                    &agent_ids,
                    enable_docker,
                    file_root.as_deref(),
                )
                .with_context(|| {
                    if panel_changed {
                        "Agent 组件未完成；上面的面板结果已经单独提交"
                    } else {
                        "Agent 组件未完成"
                    }
                })?;
        }
        if register_after_commit {
            self.register_local_node_after_commit();
        }
        if agent_first && ids.contains(AGENT) {
            println!("接入信息含节点令牌，请勿公开分享。也可在高级设置 3 重新查看。");
            if self.terminal {
                println!("{}", self.installation.access()?);
            }
            self.client_hint();
        }
        Ok(())
    }

    fn register_local_node_after_commit(&self) {
        let manual = "双组件已提交；请在面板「节点」核对，或手动登记本机节点。";
        let status = match self.installation.service.status() {
            Ok(status) => status,
            Err(_) => {
                eprintln!("无法确认 Agent 运行状态。{manual}");
                return;
            }
        };
        if !install::running(&status) {
            eprintln!("Agent 当前已停止；安装器未额外启动 Agent。{manual}");
            return;
        }
        let record = match self.installation.need_record() {
            Ok(record) => record,
            Err(_) => {
                eprintln!("无法读取 Agent 安装记录。{manual}");
                return;
            }
        };
        let health = match self.installation.health(&record.agent) {
            Ok(health) => health,
            Err(_) => {
                eprintln!("Agent 健康检查未通过，未提交节点登记。{manual}");
                return;
            }
        };
        let access: serde_json::Value = match self
            .installation
            .access()
            .and_then(|text| serde_json::from_str(&text).context("接入信息格式无效"))
        {
            Ok(access) => access,
            Err(_) => {
                eprintln!("无法安全读取 Agent 接入信息，未提交节点登记。{manual}");
                return;
            }
        };
        let Some(endpoint) = access.get("endpoint").and_then(serde_json::Value::as_str) else {
            eprintln!("Agent 接入信息缺少连接地址，未提交节点登记。{manual}");
            return;
        };
        let Some(token) = access.get("token").and_then(serde_json::Value::as_str) else {
            eprintln!("Agent 接入信息缺少节点令牌，未提交节点登记。{manual}");
            return;
        };
        let fingerprint = access
            .get("fingerprint")
            .and_then(serde_json::Value::as_str);
        let https = endpoint.starts_with("https://");
        let explicit_http = self.installation.service.transport() == Transport::Plaintext;
        let valid_fingerprint = fingerprint.is_some_and(|value| {
            value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
        });
        if endpoint.is_empty()
            || token.is_empty()
            || (!https && !endpoint.starts_with("http://"))
            || https == explicit_http
            || (https && !valid_fingerprint)
            || (!https && fingerprint.is_some())
        {
            eprintln!("Agent 接入地址与已配置传输或 HTTPS 指纹不匹配，未提交节点登记。{manual}");
            return;
        }
        let mut payload = serde_json::json!({
            "nodeId": health.node_id,
            "endpoint": endpoint,
            "token": token,
        });
        if let Some(fingerprint) = fingerprint {
            payload["fingerprint"] = serde_json::Value::String(fingerprint.into());
        }
        let input = match serde_json::to_vec(&payload) {
            Ok(input) => input,
            Err(_) => {
                eprintln!("无法生成本机节点登记输入，未提交登记。{manual}");
                return;
            }
        };
        match panel::register_local_node(&input) {
            Ok(output) if output.status.success() => {
                let stdout = String::from_utf8_lossy(&output.stdout);
                let safe_stdout = redact_registration_secrets(
                    &stdout,
                    &[token, endpoint, fingerprint.unwrap_or_default()],
                );
                if safe_stdout.trim().is_empty() {
                    println!("面板本机节点登记命令已成功返回。");
                } else {
                    print!("{}", visible_multiline(&safe_stdout));
                    if !safe_stdout.ends_with('\n') {
                        println!();
                    }
                }
                let stderr = String::from_utf8_lossy(&output.stderr);
                if !stderr.trim().is_empty() {
                    let safe_stderr = redact_registration_secrets(
                        &stderr,
                        &[token, endpoint, fingerprint.unwrap_or_default()],
                    );
                    eprintln!("面板登记成功时的诊断：{}", visible_multiline(&safe_stderr));
                }
            }
            Ok(output) => {
                let stderr = String::from_utf8_lossy(&output.stderr);
                let safe_stderr = redact_registration_secrets(
                    &stderr,
                    &[token, endpoint, fingerprint.unwrap_or_default()],
                );
                let diagnostic = safe_stderr.trim();
                if diagnostic.is_empty() {
                    eprintln!(
                        "面板节点登记失败（退出码 {:?}）。{manual}",
                        output.status.code()
                    );
                } else {
                    eprintln!(
                        "面板节点登记失败（退出码 {:?}）：{}。{manual}",
                        output.status.code(),
                        visible_multiline(diagnostic)
                    );
                }
            }
            Err(_) => eprintln!("无法调用面板本机节点登记命令。{manual}"),
        }
    }

    #[cfg(target_os = "linux")]
    fn ask_file_root(&self) -> Result<Option<PathBuf>> {
        let Some(input) = ask("文件管理授权：输入一个现有宿主绝对目录（回车不授权）：")?
        else {
            return Ok(None);
        };
        if input.is_empty() {
            return Ok(None);
        }
        let root = crate::platform::file_manager::root_dir(
            Path::new(&input),
            self.installation.service.root(),
        )?;
        println!(
            "授权根：{}。仅文件管理可列出、读写或删除此树中的文件，包括普通节点账户无权访问的文件。",
            visible(&root.display().to_string())
        );
        println!(
            "安装器只给 Agent 服务账号补齐授权根和必要上级目录的遍历权限，不额外授予列举或写入权限。"
        );
        Ok(confirmed("确认授权该目录？[y/N]：")?.then_some(root))
    }

    fn update_package_updater(&self) -> Result<()> {
        if !confirmed("部署或更新本机远程更新执行器？不会立即重启 Agent。[y/N]：")?
        {
            return Ok(());
        }
        self.installation.deploy_package_updater()?;
        println!("远程更新执行器已部署并核验。");
        Ok(())
    }

    fn update_runtime(&self) -> Result<()> {
        #[cfg(target_os = "linux")]
        {
            println!(
                "1. Docker 运行环境  2. 文件管理授权  3. 普通进程资源委派  4. 节点远程更新执行器  0. 返回"
            );
            match ask("选择项目：")?.as_deref() {
                Some("1") => (),
                Some("4") => return self.update_package_updater(),
                Some("3") => {
                    use crate::platform::NativeDelegationStatus::*;
                    let plan = self.installation.native_delegation_plan()?;
                    println!("{}", plan.note);
                    println!("不会停止 Agent、普通进程 Runner 或现有游戏进程。");
                    if !confirmed("更新普通进程 Runner 的资源委派？[y/N]：")? {
                        return Ok(());
                    }
                    match self.installation.update_native_delegation(plan)? {
                        Unregistered => println!("尚未登记普通进程 Runner，无需修改。"),
                        WaitingForIdle => println!(
                            "Runner 尚未退出，未撤销现有委派。请让实例停止并等原 Runner 退出后再重试。"
                        ),
                        NextActivation {
                            enabled: true,
                            runner_active: true,
                        } => println!(
                            "下次激活的委派配置已核验。当前 Runner 未停止；旧 Runner 不会取得新启动环境，待实例排空后可从菜单 3 重载普通进程插件以尝试切换。"
                        ),
                        NextActivation {
                            enabled: true,
                            runner_active: false,
                        } => {
                            println!("下次激活的委派配置已核验；实际控制器由新 Runner 启动时验证。")
                        }
                        NextActivation { enabled: false, .. } => {
                            println!("已核验普通进程 Runner 单元未配置资源委派。")
                        }
                    }
                    return Ok(());
                }
                Some("2") => {
                    let current = self.installation.file_root()?;
                    println!(
                        "当前授权：{}",
                        current
                            .as_deref()
                            .map_or_else(|| "未授权".into(), |p| visible(&p.display().to_string()))
                    );
                    println!("1. 设置 / 换根  2. 撤销  3. 更新现有文件执行器（保留授权）");
                    println!("4. 修复当前授权的目录遍历权限  0. 返回");
                    return match ask("选择操作：")?.as_deref() {
                        Some("1") => {
                            if let Some(root) = self.ask_file_root()? {
                                self.installation.configure_files(Some(&root))?;
                                println!("授权已生效；尚未启用的插件可从菜单 5 启用。");
                            }
                            Ok(())
                        }
                        Some("2")
                            if confirmed("撤销授权，停止文件 Worker 并保留业务数据？[y/N]：")? =>
                        {
                            self.installation.configure_files(None)?;
                            println!("授权已撤销，保留业务数据。");
                            Ok(())
                        }
                        Some("3") => {
                            if let Some(package) = self.package()? {
                                println!("整包 SHA-256：{}", package.fingerprint());
                                println!(
                                    "仅短暂中断文件执行器，保留当前授权根和代次，不停止 Agent 或游戏；先等待文件任务结束。"
                                );
                                if confirmed("用所选离线包更新文件执行器？[y/N]：")?
                                {
                                    self.installation.update_file_executor(&package)?;
                                    println!("已核验新版执行器及原授权，刷新节点目录能力后使用。");
                                }
                            }
                            Ok(())
                        }
                        Some("4") => {
                            if confirmed(
                                "只补齐当前授权所需的遍历权限？不换根、不重启服务。[y/N]：",
                            )? {
                                self.installation.repair_file_traversal()?;
                                println!(
                                    "已用 Agent 服务身份核验当前授权根的遍历权限；授权根和代次不变。"
                                );
                            }
                            Ok(())
                        }
                        _ => Ok(()),
                    };
                }
                _ => return Ok(()),
            }
            let plan = self.installation.runtime_plan()?;
            println!("{}", plan.note);
            if plan.grants_docker() {
                println!("{DOCKER_ACCESS_WARNING}");
            }
            println!("仅在服务权限需要变化时短暂重启运行中的 Agent；不会重启 Docker 或停止容器。");
            if !confirmed("更新本节点的运行环境？[y/N]：")? {
                println!("已取消，未修改运行环境。");
                return Ok(());
            }
            self.installation.update_runtime(plan)
        }
        #[cfg(not(target_os = "linux"))]
        {
            println!("4. 节点远程更新执行器  0. 返回");
            if ask("选择项目：")?.as_deref() == Some("4") {
                self.update_package_updater()?;
            }
            Ok(())
        }
    }

    fn status(&self) -> Result<()> {
        let (record, plugins) = self.installation.overview()?;
        let status = self.installation.service.status()?;
        let record = record.context("没有完整安装记录")?;
        println!(
            "Agent {}，SHA-256 {}，{}",
            visible(&record.agent.version),
            record.agent.digest,
            visible(&install::status_text(&status))
        );
        if install::running(&status) {
            let health = self.installation.health(&record.agent)?;
            println!(
                "节点 {}，本次启动 {}",
                visible(&health.node_id),
                visible(&health.boot_id)
            );
        }
        match record.client {
            Some(client) => {
                self.installation.files.verify_build(CLIENT, &client)?;
                println!(
                    "调试客户端 {}，SHA-256 {}",
                    visible(&client.version),
                    client.digest
                );
            }
            None => println!("调试客户端：未安装"),
        }
        if plugins.is_empty() {
            println!("已装插件：无");
        }
        for plugin in plugins.values() {
            println!(
                "{} {}  {}  {}  代次 {}",
                visible(&plugin.plugin_id),
                visible(&plugin.plugin_version),
                plugin.digest,
                plugin_state(plugin),
                plugin.generation.map_or("—".to_owned(), |x| x.to_string())
            );
            if let Some(manifest) = &plugin.manifest {
                print_manifest(manifest);
            }
            if let Some(path) = &plugin.config_path {
                println!("  配置位置：{}", visible(&path.display().to_string()));
            }
            if let Some(problem) = &plugin.problem {
                println!("  原因：{}", visible(problem));
            }
            if !plugin.stopping_generations.is_empty() {
                println!("  未确认退出的代次：{:?}", plugin.stopping_generations);
            }
        }
        Ok(())
    }

    fn power(&self) -> Result<()> {
        println!("1. 启动 Agent  2. 停止所有 GSM 进程  3. 仅重启 Agent  0. 返回");
        match ask("选择：")?.as_deref() {
            Some("1") => {
                let h = self.installation.start()?;
                println!(
                    "Agent 已就绪：{}（启动标识 {}）",
                    visible(&h.agent_version),
                    visible(&h.boot_id)
                );
            }
            Some("2") => {
                if confirmed("确认停止本安装的所有 GSM 进程？不停止游戏、Docker 或容器。[y/N]：")?
                {
                    self.installation.stop_all()?;
                    println!("本安装的 GSM 进程已停止，配置和授权已保留。");
                }
            }
            Some("3") => {
                if confirmed("确认仅重启 Agent？[y/N]：")? {
                    self.installation.stop()?;
                    let h = self.installation.start()?;
                    println!("Agent 已重启并就绪（启动标识 {}）。", visible(&h.boot_id));
                }
            }
            Some("0" | "") | None => (),
            _ => bail!("无效的运行状态选择"),
        }
        Ok(())
    }

    fn plugin_menu(&mut self) -> Result<()> {
        self.status()?;
        println!(
            "1. 查看离线包并安装 / 更新插件  2. 重载一个插件  3. 卸载一个插件\n4. 启用插件  5. 禁用插件  6. 强停指定 Worker  0. 返回"
        );
        match ask("选择：")?.as_deref() {
            Some("1") => self.update(Some(())),
            Some("2") => self.plugin_operation(true),
            Some("3") => self.plugin_operation(false),
            Some("4") => self.plugin_activation(Some(true)),
            Some("5") => self.plugin_activation(Some(false)),
            Some("6") => self.plugin_activation(None),
            Some("0" | "") | None => Ok(()),
            _ => bail!("无效的插件操作"),
        }
    }

    fn plugin_activation(&self, enabled: Option<bool>) -> Result<()> {
        let record = self.installation.need_record()?;
        let (boot_id, plugins) = self.installation.plugin_status(&record.agent)?;
        if plugins.is_empty() {
            println!("没有已装插件。");
            return Ok(());
        }
        for plugin in plugins.values() {
            println!(
                "{}：{}，当前代次 {:?}，未退出代次 {:?}",
                visible(&plugin.plugin_id),
                plugin_state(plugin),
                plugin.worker_generation.or(plugin.generation),
                plugin.stopping_generations
            );
        }
        let Some(id) = ask("输入插件 ID（回车返回）：")?.filter(|id| !id.is_empty())
        else {
            return Ok(());
        };
        let plugin = plugins.get(&id).context("没有此已装插件")?;
        if let Some(enabled) = enabled {
            let action = if enabled { "启用" } else { "禁用" };
            if !confirmed(&format!("确认{action} {}？[y/N]：", visible(&id)))? {
                return Ok(());
            }
            let actual = self.installation.set_enabled(&id, enabled)?;
            println!("{}：{}。", visible(&id), plugin_state(&actual));
        } else {
            let boot_id = boot_id.context("Agent 没有返回运行中的启动标识；此状态无法强停")?;
            let Some(input) = ask("输入要终止的确切代次（回车返回）：")?.filter(|s| !s.is_empty())
            else {
                return Ok(());
            };
            let generation: u64 = input.parse().context("代次必须是整数")?;
            ensure!(
                plugin.worker_generation.or(plugin.generation) == Some(generation)
                    || plugin.stopping_generations.contains(&generation),
                "该代次不在已查得的实际状态，刷新后再试"
            );
            println!("强停只终止指定 Worker，可能跳过清理钩子，未收到回执的在途请求结果未知。");
            if !confirmed(&format!(
                "确认强停 {} 的代次 {generation}？[y/N]：",
                visible(&id)
            ))? {
                return Ok(());
            }
            self.installation.force_stop(&id, generation, &boot_id)?;
            println!("已确认 {} 的指定代次 {generation} 退出。", visible(&id));
        }
        Ok(())
    }

    fn plugin_operation(&self, reload: bool) -> Result<()> {
        let record = self.installation.need_record()?;
        let plugins = self.installation.plugins(&record.agent)?;
        if plugins.is_empty() {
            println!("没有已装插件。");
            return Ok(());
        }
        for plugin in plugins.values() {
            println!(
                "{} {}",
                visible(&plugin.plugin_id),
                visible(&plugin.plugin_version)
            );
        }
        let Some(id) = ask("输入一个插件 ID（回车返回）：")? else {
            return Ok(());
        };
        if id.is_empty() {
            return Ok(());
        }
        let selected = plugins.get(&id).context("没有此已装插件")?;
        if reload {
            ensure!(
                selected.enabled && !selected.uninstall_pending,
                "只可重载已启用且未待卸载的插件"
            );
            if let Some(path) = &selected.config_path {
                println!("配置位置：{}", visible(&path.display().to_string()));
            }
            if selected.custom_reload && selected.ready {
                println!("将由原 Worker 应用配置。");
            } else {
                println!("需要停启 Worker 时，此插件将暂不可用；不会重启依赖插件。");
            }
        }
        if cfg!(windows) && !reload && selected.uninstall_pending {
            println!(
                "该插件上次未卸载完。若仍提示无法确认 Worker 退出，请从管理菜单停止 Agent，再回这里确认重试。重试不会强停旧 Worker，也不会跳过独立所有者检查。"
            );
        }
        if !reload
            && !confirmed(&format!(
                "卸载 {} 及其自有版本文件，保留插件配置？[y/N]：",
                visible(&id)
            ))?
        {
            return Ok(());
        }
        self.installation.reload_or_remove(&id, reload)?;
        println!(
            "{} {}。",
            visible(&id),
            if reload { "已重载" } else { "已卸载" }
        );
        Ok(())
    }

    fn remove(&self, first: bool) -> Result<()> {
        if !first {
            println!("1. 卸载一个插件  2. 仅卸载调试客户端  3. 全部卸载（含 Agent）  0. 返回");
        }
        match if first {
            Some("3".to_owned())
        } else {
            ask("选择：")?
        }
        .as_deref()
        {
            Some("1") => self.plugin_operation(false),
            Some("2") => {
                if confirmed("仅移除调试客户端程序，保留 Agent、插件和节点身份？[y/N]：")?
                {
                    self.installation.remove_client()?;
                    println!("调试客户端已卸载。");
                }
                Ok(())
            }
            Some("3") => {
                println!(
                    "停止并取消后台登记，删除所管理的程序、插件和节点凭据；保留安装根、插件配置、历史日志、调试客户端用户保存的连接资料、原始导入文件及其他无关文件。请先关闭调试客户端。\n目标：{}",
                    visible(&self.installation.service.root().display().to_string())
                );
                if confirmed("确认全部卸载？[y/N]：")? {
                    self.installation.uninstall()?;
                }
                Ok(())
            }
            Some("0" | "") | None => Ok(()),
            _ => bail!("无效的卸载操作"),
        }
    }

    fn advanced(&mut self, first: bool) -> Result<()> {
        println!(
            "安装位置：{}\n管理 gRPC：{}\n监听：{}\n接入地址：{}",
            visible(&self.installation.service.root().display().to_string()),
            self.installation.service.transport().label(),
            self.installation.service.listen(),
            self.installation
                .service
                .advertise()
                .unwrap_or("从监听地址生成")
        );
        if self.installation.service.transport() == Transport::Plaintext {
            println!("{PLAINTEXT_WARNING}");
        }
        println!(
            "1. 安装位置（仅首装前）  2. 网络（管理传输、绑定 IP、端口及接入地址）\n3. 查看节点接入信息      4. 调试客户端启动方式\n5. 前台启动调试客户端    6. 查看 Agent 日志\n0. 返回"
        );
        match ask("选择：")?.as_deref() {
            Some("1") => {
                ensure!(
                    first && !self.discovered,
                    "已有托管登记；不支持在线搬迁安装目录"
                );
                let Some(path) = ask("输入绝对安装目录（不加引号，回车保持原值）：")?
                else {
                    return Ok(());
                };
                if path.is_empty() {
                    return Ok(());
                }
                let path = PathBuf::from(path);
                ensure!(path.is_absolute(), "安装目录必须是绝对路径");
                self.installation = Installation::new(Service::new(
                    &path,
                    self.installation.service.listen(),
                    self.installation.service.advertise(),
                    self.installation.service.transport(),
                )?);
                Ok(())
            }
            Some("2") => self.network(first),
            Some("3") => {
                println!(
                    "此接入信息含令牌，请勿分享：\n{}",
                    self.installation.access()?
                );
                Ok(())
            }
            Some("4") => {
                self.client_hint();
                Ok(())
            }
            Some("5") => {
                ensure!(
                    self.terminal,
                    "请在交互终端中启动客户端，或使用菜单 4 查看命令"
                );
                println!("打开调试客户端随后输出的本机 HTTP 地址。");
                self.installation.run_client(|| {
                    let _ = ask("按回车停止调试客户端并返回管理菜单。\n")?;
                    Ok(())
                })
            }
            Some("6") => {
                println!("{}", visible_multiline(&self.installation.service.logs()?));
                Ok(())
            }
            Some("0" | "") | None => Ok(()),
            _ => bail!("无效的高级设置操作"),
        }
    }

    fn network(&mut self, first: bool) -> Result<()> {
        let service = &self.installation.service;
        let current = service.listen();
        let Some(transport) = ask(&format!(
            "管理与文件传输：1. HTTPS（默认）  2. HTTP（明文直连）  0. 返回 [回车保持 {}]：",
            service.transport().label()
        ))?
        else {
            return Ok(());
        };
        let Some(transport) = select_transport(&transport, service.transport())? else {
            return Ok(());
        };
        if transport == Transport::Plaintext {
            println!("{PLAINTEXT_WARNING}");
        }
        let Some(ip) = ask(&format!("绑定 IP [{}]：", current.ip()))? else {
            return Ok(());
        };
        let ip: IpAddr = if ip.is_empty() {
            current.ip()
        } else {
            ip.parse().context("请输入有效的 IPv4 或 IPv6 地址")?
        };
        let Some(port) = ask(&format!("端口 [{}]：", current.port()))? else {
            return Ok(());
        };
        let port = if port.is_empty() {
            current.port()
        } else {
            port.parse().context("端口必须在 1 到 65535 之间")?
        };
        let scheme = transport.scheme();
        let Some(address) = ask(&format!(
            "显式接入地址（要求 {scheme}://；回车保持原地址，- 清空并按监听地址生成）："
        ))?
        else {
            return Ok(());
        };
        let advertise = match address.as_str() {
            "" => service.advertise(),
            "-" => None,
            input => Some(input),
        };
        let listen = SocketAddr::new(ip, port);
        let mut next = service.with_network(listen, advertise, transport)?;
        if transport.is_https() {
            println!(
                "浏览器直传必须信任实际 HTTPS 证书。Linux 需让专用 Agent 账户能读取证书与私钥；私钥不要公开，也不要为此放开整棵目录权限。"
            );
            let Some(cert) = ask("服务器证书 PEM 绝对路径（回车保持；- 恢复自签）：")?
            else {
                return Ok(());
            };
            if cert == "-" {
                next = next.with_https_files(None)?;
            } else if !cert.is_empty() {
                let Some(key) = ask("对应私钥 PEM 绝对路径（回车取消）：")? else {
                    return Ok(());
                };
                if key.is_empty() {
                    return Ok(());
                }
                next = next.with_https_files(Some((cert.into(), key.into())))?;
            }
        }
        if &next == service {
            println!("设置未变化，不会重启 Agent。");
            return Ok(());
        }
        if !ip.is_loopback() {
            println!(
                "非本机绑定将让网络中可达的客户端尝试连接；节点仍要求令牌。请按需要设置防火墙，并妥善保管令牌。"
            );
        }
        println!(
            "拟使用 {}，监听 {listen}，接入地址 {}。",
            transport.label(),
            advertise.unwrap_or("按监听地址生成")
        );
        if first {
            ensure!(!self.discovered, "先清理未完成安装，再修改高级设置");
            self.installation = Installation::new(next);
            println!("设置已选定，将在确认安装后生效。");
        } else {
            println!(
                "网络设置不能热重载。应用后，运行中的 Agent 将重启一次并断开旧连接；停止状态保持停止。"
            );
            if !confirmed("确认更改设置？[y/N]：")? {
                println!("已取消，未修改设置。");
                return Ok(());
            }
            self.installation = self.installation.reconfigure(next)?;
            println!("网络设置已保存。请用新的接入地址连接。");
        }
        Ok(())
    }

    fn client_hint(&self) {
        match self.installation.client_command() {
            Ok((exe, _)) => {
                println!(
                    "高级设置 5 可前台启动并接入本机节点。也可在自己的普通终端用 --enter-node 启动，按提示输入高级设置 3 的接入信息；打开客户端输出的本机 URL。"
                );
                let exe = exe.display().to_string();
                if cfg!(windows) {
                    println!(
                        "PowerShell：& '{}' --enter-node",
                        visible(&exe.replace('\'', "''"))
                    );
                } else {
                    println!(
                        "终端：'{}' --enter-node",
                        visible(&exe.replace('\'', "'\\''"))
                    );
                }
            }
            Err(error) => println!("调试客户端：{}", visible(&format!("{error:#}"))),
        }
    }
}

#[cfg(windows)]
fn terminal_color() -> bool {
    use windows_sys::Win32::System::Console::{
        ENABLE_VIRTUAL_TERMINAL_PROCESSING, GetConsoleMode, GetStdHandle, STD_OUTPUT_HANDLE,
        SetConsoleMode,
    };
    let mut mode = 0;
    // 控制台不支持 VT 时只输出文本，不显示裸转义字符。
    unsafe {
        let handle = GetStdHandle(STD_OUTPUT_HANDLE);
        GetConsoleMode(handle, &mut mode) != 0
            && SetConsoleMode(handle, mode | ENABLE_VIRTUAL_TERMINAL_PROCESSING) != 0
    }
}

#[cfg(not(windows))]
fn terminal_color() -> bool {
    true
}

fn ask(prompt: &str) -> Result<Option<String>> {
    print!("{prompt}");
    io::stdout().flush()?;
    let mut input = String::new();
    if io::stdin().read_line(&mut input)? == 0 {
        return Ok(None);
    }
    Ok(Some(input.trim().to_owned()))
}

fn confirmed(prompt: &str) -> Result<bool> {
    Ok(ask(prompt)?.is_some_and(|text| text.eq_ignore_ascii_case("y")))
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

fn should_register_local_node(
    agent_selected: bool,
    panel_selected: bool,
    agent_installed: bool,
    panel_installed: bool,
) -> bool {
    agent_selected && panel_selected && (!agent_installed || !panel_installed)
}

fn redact_registration_secrets(text: &str, secrets: &[&str]) -> String {
    let mut safe = text.to_owned();
    for secret in secrets.iter().copied().filter(|secret| !secret.is_empty()) {
        safe = safe.replace(secret, "[已隐藏]");
    }
    safe.chars().take(4096).collect()
}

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

fn compatibility_choice(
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
                "需同时选择包内兼容的 Agent {version}；不会自动补装。"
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

fn print_manifest(manifest: &Manifest) {
    if let Some(name) = &manifest.name {
        println!("  名称：{}", visible(name));
    }
    if let Some(description) = &manifest.description {
        println!("  说明：{}", visible(description));
    }
    let target = format!("{}/{}", visible(&manifest.os), visible(&manifest.arch));
    let supported = if manifest.supported_targets.is_empty() {
        target.clone()
    } else {
        manifest
            .supported_targets
            .iter()
            .map(|t| format!("{}/{}", visible(&t.os), visible(&t.arch)))
            .collect::<Vec<_>>()
            .join("、")
    };
    println!("  包目标：{target}；支持：{supported}");
    println!(
        "  要求 Agent 版本：{}；Worker IPC v{}",
        manifest
            .agent_version_requirement
            .as_deref()
            .map_or_else(|| "未声明范围".into(), visible),
        manifest.ipc_major
    );
    if !manifest.dependencies.is_empty() {
        let dependencies = manifest
            .dependencies
            .iter()
            .map(|dep| match &dep.version_requirement {
                Some(version) => format!("{} {}", visible(&dep.id), visible(version)),
                None => visible(&dep.id),
            })
            .collect::<Vec<_>>()
            .join("、");
        println!("  必需插件：{dependencies}");
    }
}

fn plugin_state(plugin: &install::Plugin) -> &'static str {
    match (plugin.uninstall_pending, plugin.enabled, plugin.ready) {
        (true, _, _) => "待完成卸载",
        (false, false, _) => "已禁用",
        (false, true, true) => "已启用、已就绪",
        (false, true, false) => "已启用、未就绪",
    }
}

fn visible(value: &str) -> String {
    value
        .chars()
        .map(|ch| if ch.is_control() { '�' } else { ch })
        .collect()
}

fn visible_multiline(value: &str) -> String {
    value.lines().map(visible).collect::<Vec<_>>().join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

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
        assert!(allowed && reason.unwrap().contains("同时选择"));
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
        }
        assert_eq!(manifest["plugins"][5]["defaultSelected"], false);
        assert_eq!(manifest["plugins"][6]["defaultSelected"], false);
        Ok(())
    }
}
