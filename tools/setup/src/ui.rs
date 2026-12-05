use crate::{
    archive::{self, Package},
    install::{self, Installation},
    platform::{self, Service},
    state::{self, AGENT, CLIENT},
    transport::Transport,
};
use anyhow::{Context, Result, bail, ensure};
use std::{
    collections::BTreeSet,
    io::{self, IsTerminal, Write},
    net::{IpAddr, Ipv4Addr, SocketAddr},
    path::{Path, PathBuf},
};

const DEFAULT_PORT: u16 = 4941;
const PLAINTEXT_WARNING: &str = "明文不加密节点令牌、请求或响应，也无法验证节点身份。仅建议在可信内网或加密隧道内使用；不建议用于公网或不可信网络。";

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
            let pending = self.discovered && self.installation.files.transaction()?.is_some();
            let first = !self.discovered || self.installation.files.record()?.is_none();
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
                    "1. 查看状态与版本        2. 启动 / 停止 / 重启\n3. 热重载插件            4. 从离线包安装 / 更新\n5. 管理插件              6. 卸载组件 / 全部卸载\n7. 高级设置              0. 退出"
                );
            }
            println!("Panel：未提供");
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
                "8" if pending => self
                    .installation
                    .recover()
                    .map(|()| println!("恢复已完成；请核对当前状态。")),
                _ if pending => {
                    println!("请先选择 8 恢复，或选择 0 退出。");
                    continue;
                }
                "" if first => self.update(None),
                "4" => self.update(None),
                "1" if !first => self.status(),
                "2" if !first => self.power(),
                "3" if !first => self.plugin_operation(true),
                "5" if !first => self.plugin_menu(),
                "6" if self.discovered => self.remove(first),
                "7" => self.advanced(first),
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

    fn package(&self) -> Result<Option<Package>> {
        let discovery = archive::discover(&self.source)?;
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
                "{}. {}：",
                index + 1,
                visible(&package.path().display().to_string())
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
        let (record, plugins) = if missing_agent {
            println!("Agent 程序缺失；请先用原包单独选择 gsm-agent 修复，节点状态将保留。");
            (self.installation.files.record()?, Default::default())
        } else if self.discovered {
            self.installation.overview()?
        } else {
            (None, Default::default())
        };
        let missing_client = record.as_ref().is_some_and(|r| r.client.is_some())
            && !state::regular(&self.installation.files.binary(CLIENT))?;
        let first = record.is_none();
        let mut listed: Vec<_> = package
            .manifest()
            .components
            .iter()
            .filter(|c| only_plugins.is_none() || c.kind == "plugin")
            .collect();
        listed.sort_by(|a, b| a.id.cmp(&b.id));
        let mut eligible = BTreeSet::new();
        for component in &listed {
            let title = visible(&component.id);
            if !matches!(component.kind.as_str(), "agent" | "devClient" | "plugin") {
                println!("{title}：此组件未提供安装业务。");
                continue;
            }
            eligible.insert(component.id.clone());
            let candidate = install::component_build(component)?;
            let old = install::installed_build(record.as_ref(), &plugins, &component.id);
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
        let Some(input) = ask(if first {
            "选择组件 ID（逗号分隔；回车默认全选；- 返回）："
        } else {
            "选择组件 ID（逗号分隔；* 全选；回车或 - 返回）："
        })?
        else {
            return Ok(());
        };
        let ids = parse_selection(&input, &eligible, first)?;
        if ids.is_empty() {
            println!("未选择组件，未作修改。");
            return Ok(());
        }
        let selected: Vec<_> = listed.into_iter().filter(|c| ids.contains(&c.id)).collect();
        install::validate_dependencies(&selected, record.as_ref())?;
        println!(
            "选中：{}",
            ids.iter().cloned().collect::<Vec<_>>().join("，")
        );
        if first {
            println!(
                "将安装到 {}，管理 gRPC 使用 {}，监听 {}，安装成功后启动并验证节点。",
                visible(&self.installation.service.root().display().to_string()),
                self.installation.service.transport().label(),
                self.installation.service.listen()
            );
            if self.installation.service.transport() == Transport::Plaintext {
                println!("{PLAINTEXT_WARNING}");
            }
        } else {
            println!(
                "仅应用所选变化；运行中的插件单独热换，框架变化才重启一次，原来停止则保持停止。关闭正在使用待更新程序的调试客户端。"
            );
        }
        println!("只确认你信任来源的离线包；摘要不是发行方签名。");
        if !confirmed("确认应用？[y/N]：")? {
            println!("已取消，未修改安装。");
            return Ok(());
        }
        self.installation.apply(&package, &ids)?;
        if first {
            println!("接入信息含节点令牌，请勿公开分享。也可在高级设置 3 重新查看。");
            if self.terminal {
                println!("{}", self.installation.access()?);
            }
            self.client_hint();
        }
        Ok(())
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
                if plugin.ready {
                    "已就绪"
                } else {
                    "未就绪"
                },
                plugin.generation.map_or("—".to_owned(), |x| x.to_string())
            );
        }
        Ok(())
    }

    fn power(&self) -> Result<()> {
        println!("1. 启动  2. 停止  3. 重启  0. 返回");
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
                self.installation.stop()?;
                println!("Agent 已停止。");
            }
            Some("3") => {
                if confirmed("确认停止后重新启动？[y/N]：")? {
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
        println!("1. 查看离线包并安装 / 更新插件  2. 热重载一个插件  3. 卸载一个插件  0. 返回");
        match ask("选择：")?.as_deref() {
            Some("1") => self.update(Some(())),
            Some("2") => self.plugin_operation(true),
            Some("3") => self.plugin_operation(false),
            Some("0" | "") | None => Ok(()),
            _ => bail!("无效的插件操作"),
        }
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
        ensure!(plugins.contains_key(&id), "没有此已装插件");
        if !reload
            && !confirmed(&format!(
                "只卸载 {} 及其自有版本文件？[y/N]：",
                visible(&id)
            ))?
        {
            return Ok(());
        }
        self.installation.reload_or_remove(&id, reload)?;
        println!(
            "{} {}。",
            visible(&id),
            if reload { "已热重载" } else { "已卸载" }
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
                    "停止并取消后台登记，删除所管理的程序、插件和节点凭据；保留安装根、历史日志、调试客户端用户保存的连接资料、原始导入文件及其他无关文件。请先关闭调试客户端。\n目标：{}",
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
            "管理 gRPC：1. HTTPS（默认）  2. HTTP（明文）  0. 返回 [回车保持 {}]：",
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
        let next = service.with_network(listen, advertise, transport)?;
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

fn parse_selection(
    input: &str,
    allowed: &BTreeSet<String>,
    first: bool,
) -> Result<BTreeSet<String>> {
    match input {
        "*" => Ok(allowed.clone()),
        "" if first => Ok(allowed.clone()),
        "" | "-" => Ok(BTreeSet::new()),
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
    fn install_default_selects_all_but_update_default_changes_nothing() -> Result<()> {
        let allowed = [AGENT.into(), "future.plugin".into()].into_iter().collect();
        assert_eq!(parse_selection("", &allowed, true)?, allowed);
        assert!(parse_selection("", &allowed, false)?.is_empty());
        assert!(parse_selection("-", &allowed, true)?.is_empty());
        assert_eq!(parse_selection(AGENT, &allowed, true)?.len(), 1);
        assert_eq!(parse_selection("future.plugin", &allowed, false)?.len(), 1);
        assert!(parse_selection("unknown", &allowed, false).is_err());
        Ok(())
    }
}
