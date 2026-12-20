use super::*;
use gsm_plugin_manifest::Manifest;

pub(super) fn confirm_install(
    theme: &super::super::term::Theme,
    ask: impl FnOnce(&super::super::term::Theme, &str, bool) -> Result<bool>,
) -> Result<bool> {
    if !theme.terminal {
        return Ok(false);
    }
    ask(theme, "确认按以上摘要安装或更新？", true)
}

#[cfg(target_os = "linux")]
pub(super) fn confirm_docker_install(
    theme: &super::super::term::Theme,
    ask: impl FnOnce(&super::super::term::Theme, &str, bool) -> Result<bool>,
) -> Result<bool> {
    ask(
        theme,
        "未检测到可用的 Docker Engine，是否现在运行 LinuxMirrors 脚本安装？",
        true,
    )
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Mode {
    Single,
    Manager,
    Process,
    Custom,
    Maintain,
}

impl Mode {
    pub fn label(self) -> &'static str {
        match self {
            Self::Single => "单机（面板 + 本机 Agent）",
            Self::Manager => "多节点 · 管理节点（仅面板，初始化时固定多节点模式）",
            Self::Process => "多节点 · 进程节点（仅 Agent 与推荐插件，手工登记）",
            Self::Custom => "自定义安装",
            Self::Maintain => "存量维护、修复或保留数据重装",
        }
    }

    pub fn quick(self) -> bool {
        matches!(self, Self::Single | Self::Manager | Self::Process)
    }

    pub fn require_components(
        self,
        components: &[Component],
        signature: &archive::SignatureStatus,
    ) -> Result<()> {
        if !self.quick() {
            return Ok(());
        }
        signature.require(false, false)?;
        for (required, id, kind) in [
            (self != Self::Manager, AGENT, "agent"),
            (self != Self::Process, panel::ID, "panel"),
        ] {
            ensure!(
                !required || components.iter().any(|c| c.id == id && c.kind == kind),
                "当前离线包缺少 {id}，无法使用此模式。请返回改用自定义或另选离线包"
            );
        }
        Ok(())
    }
}

pub(super) fn clean_root(
    installation: &install::Installation,
    panel_root: &Path,
    panel_owned: bool,
) -> Result<bool> {
    // 全卸后仍保留 Agent 日志、面板目录归属和网络设置；它们不是安装记录。
    if installation.ensure_unclaimed().is_err() {
        return Ok(false);
    }
    if !state::directory(panel_root)? {
        return Ok(true);
    }
    if !panel_owned {
        // 与两端安装预检一致，未登记的非空面板目录不能接管。
        return Ok(fs::read_dir(panel_root)?.next().transpose()?.is_none());
    }
    let data = panel_root.join("data");
    let updater = panel_root.join("updater");
    Ok(
        !state::regular(&panel_root.join(state::executable(panel::ID)))?
            && (!state::directory(&data)? || fs::read_dir(data)?.next().transpose()?.is_none())
            && (!state::directory(&updater)?
                || !state::regular(&updater.join(state::executable("gsm-panel-updater")))?),
    )
}

pub(super) fn database_snapshot(data: &Path) -> Result<(String, Option<String>)> {
    let wal = data.join("panel.sqlite-wal");
    Ok((
        state::file_digest(&data.join("panel.sqlite"))?,
        state::regular(&wal)?
            .then(|| state::file_digest(&wal))
            .transpose()?,
    ))
}

pub(super) fn panel_default() -> panel::Network {
    let mut network = panel::Network::default();
    network
        .listen
        .set_ip(std::net::Ipv6Addr::UNSPECIFIED.into());
    network
}

fn process_endpoint(host: &str) -> Result<String> {
    let ip = host
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(host);
    if let Ok(ip) = ip.parse::<IpAddr>() {
        let ip = canonical_ip(ip);
        ensure!(
            !ip.is_unspecified() && !ip.is_loopback(),
            "请填写管理节点可达的 IP，不能用通配或回环地址"
        );
        return Ok(format!("https://{}", SocketAddr::new(ip, DEFAULT_PORT)));
    }
    ensure!(
        !host.is_empty()
            && !host.trim_end_matches('.').eq_ignore_ascii_case("localhost")
            && !host.contains([':', '/', '[', ']']),
        "请仅填写管理节点可达的主机名或 IP，不带协议、端口或路径"
    );
    let endpoint = format!("https://{host}:{DEFAULT_PORT}");
    Transport::Https.validate_network(
        (std::net::Ipv6Addr::UNSPECIFIED, DEFAULT_PORT).into(),
        Some(&endpoint),
    )?;
    Ok(endpoint)
}

pub(super) fn quick_agent(
    service: &platform::Service,
    host: Option<&str>,
) -> Result<platform::Service> {
    if let Some(host) = host {
        let endpoint = process_endpoint(host)?;
        service
            .with_network(
                (std::net::Ipv6Addr::UNSPECIFIED, DEFAULT_PORT).into(),
                Some(&endpoint),
                Transport::Https,
            )?
            .with_https_files(None)
    } else {
        service.with_network(
            (std::net::Ipv4Addr::LOCALHOST, DEFAULT_PORT).into(),
            None,
            Transport::Plaintext,
        )
    }
}

pub(super) fn skip_dependents(
    ids: &mut BTreeSet<String>,
    manifests: &BTreeMap<String, Manifest>,
    components: &[&Component],
    skipped: &mut BTreeMap<String, String>,
) {
    loop {
        let before = ids.len();
        for component in components.iter().filter(|c| c.kind == "plugin") {
            let id = &component.id;
            if !ids.contains(id) {
                continue;
            }
            let dependencies = component.dependencies.iter().map(|d| d.id.as_str()).chain(
                manifests
                    .get(id)
                    .into_iter()
                    .flat_map(|m| m.dependencies.iter().map(|d| d.id.as_str())),
            );
            for dep in dependencies {
                if !ids.contains(dep) {
                    ids.remove(id);
                    skipped.insert(
                        id.clone(),
                        format!("缺少硬依赖 {dep}（未选、不可用或已跳过）"),
                    );
                    break;
                }
            }
        }
        if before == ids.len() {
            break;
        }
    }
}

#[cfg(any(target_os = "linux", test))]
pub(super) fn skip_docker(
    ids: &mut BTreeSet<String>,
    manifests: &BTreeMap<String, Manifest>,
    components: &[&Component],
    skipped: &mut BTreeMap<String, String>,
    reason: &str,
) {
    if ids.remove(install::DOCKER_PLUGIN) {
        skipped.insert(install::DOCKER_PLUGIN.to_owned(), reason.to_owned());
        skip_dependents(ids, manifests, components, skipped);
    }
}

pub(super) fn tls_snapshot(
    agent: Option<&platform::Service>,
    panel: Option<&panel::Network>,
) -> Result<Vec<String>> {
    let mut digests = Vec::new();
    if let Some((cert, key)) = agent.and_then(platform::Service::https_files) {
        let temp = tempfile::tempdir()?;
        gsm_node_api::Identity::load_or_create(
            temp.path(),
            Some(gsm_node_api::ConfiguredTls {
                cert_path: cert.clone(),
                key_path: key.clone(),
                publish_fingerprint: true,
            }),
        )
        .context("Agent 外部证书与私钥未通过预检，请检查后重试")?;
        for path in [cert, key] {
            digests.push(state::file_digest(&path.canonicalize()?)?);
        }
    }
    if let Some(network) = panel {
        for path in [&network.tls_cert, &network.tls_key].into_iter().flatten() {
            digests.push(state::file_digest(&path.canonicalize()?)?);
        }
    }
    Ok(digests)
}

impl Menu {
    pub(super) fn choose_mode(&self) -> Result<Option<Mode>> {
        let modes = [Mode::Single, Mode::Manager, Mode::Process, Mode::Custom];
        let mut items = modes.map(|m| SelectItem::new(m.label()));
        items[0] = SelectItem::new(Mode::Single.label()).with_badge(Badge::Ok("默认推荐".into()));
        Ok(select(&self.theme, "选择首装模式", &items, 0, true)?.map(|i| modes[i]))
    }

    pub(super) fn quick_panel(&self) -> Result<Option<panel::Network>> {
        let mut network = panel_default();
        let modes = [
            SelectItem::new("HTTP（默认）"),
            SelectItem::new("HTTPS（已有 PEM 证书目录）"),
        ];
        match select(
            &self.theme,
            "选择面板协议（Agent 固定本机 HTTP/2 明文）",
            &modes,
            0,
            true,
        )? {
            Some(0) => (),
            Some(1) => {
                let Some(dir) = ask_input(
                    &self.theme,
                    "证书绝对目录（优先 fullchain.pem + privkey.pem，回车取消）：",
                )?
                .filter(|s| !s.is_empty()) else {
                    return Ok(None);
                };
                let (cert, key) = preferred_pair(Path::new(&dir))?;
                network.tls_cert = Some(cert);
                network.tls_key = Some(key);
            }
            _ => return Ok(None),
        }
        Ok(Some(network))
    }

    pub(super) fn ask_bootstrap(
        &self,
        retained: bool,
        multi_node: bool,
    ) -> Result<Option<panel::Bootstrap>> {
        let mut bootstrap = panel::Bootstrap {
            credentials: None,
            retained,
            multi_node,
        };
        if retained {
            let items = [
                SelectItem::new("沿用原管理员（默认）"),
                SelectItem::new("为尚未初始化的库提供凭据（不覆盖原管理员）"),
            ];
            match select(&self.theme, "检测到保留的面板数据库", &items, 0, true)? {
                Some(0) => return Ok(Some(bootstrap)),
                Some(1) => (),
                _ => return Ok(None),
            }
        }
        let Some(name) = super::super::widgets::retry_valid(
            &self.theme,
            || ask_input(&self.theme, "首个管理员用户名（1–64 个字符）："),
            |name| panel::validate_username(&name),
        )?
        else {
            return Ok(None);
        };
        let Some(password) =
            super::super::widgets::ask_new_password(&self.theme, panel::validate_password)?
        else {
            return Ok(None);
        };
        bootstrap.credentials = Some(panel::Credentials::new(&name, password)?);
        Ok(Some(bootstrap))
    }

    #[cfg(target_os = "linux")]
    pub(super) fn host_inputs(
        &self,
        mode: Mode,
        ids: &BTreeSet<String>,
        agent_first: bool,
        plugins: &BTreeMap<String, install::Plugin>,
        host: &mut install::HostOptions,
    ) -> Result<()> {
        if ids.contains(install::DOCKER_PLUGIN) && !plugins.contains_key(install::DOCKER_PLUGIN) {
            if !agent_first {
                host.enable_docker =
                    platform::existing_access(&self.installation.service).unwrap_or(false);
            }
        }
        if agent_first && ids.contains(install::FILE_PLUGIN) {
            let prompt = if mode.quick() {
                "文件管理授权目录（必须填写现有宿主绝对目录）："
            } else {
                "文件管理授权目录（现有宿主绝对目录，回车暂不授权并禁用文件插件）："
            };
            let input = ask_input(&self.theme, prompt)?.context("已取消目录授权，未安装")?;
            ensure!(
                !input.is_empty() || !mode.quick(),
                "快捷安装文件管理需要授权目录，请重新填写或使用自定义"
            );
            if !input.is_empty() {
                host.files = Some(platform::file_manager::Authorization::inspect(
                    Path::new(&input),
                    self.installation.service.root(),
                )?);
            }
        }
        Ok(())
    }

    #[cfg(target_os = "linux")]
    pub(super) fn fresh_docker_host(
        &self,
        ids: &mut BTreeSet<String>,
        manifests: &BTreeMap<String, Manifest>,
        components: &[&Component],
        skipped: &mut BTreeMap<String, String>,
        host: &mut install::HostOptions,
    ) -> Result<bool> {
        if !ids.contains(install::DOCKER_PLUGIN) {
            return Ok(false);
        }
        match platform::running_engine() {
            Ok(engine) => {
                host.enable_docker = true;
                host.docker_plan = Some(engine.plan);
                host.engine = Some(Ok(engine));
                Ok(false)
            }
            Err(reason) => {
                if let Err(unavailable) = platform::docker::ensure_installable() {
                    let note = format!("无法复用或自动安装 Docker：{unavailable:#}");
                    self.theme.warn(&note);
                    skip_docker(ids, manifests, components, skipped, &note);
                    return Ok(false);
                }
                self.theme
                    .warn(format!("未检测到可用的 Docker Engine：{reason:#}"));
                self.theme.warn(
                    "选择「是」后需继续核对最终安装摘要；确认安装时会联网运行 LinuxMirrors 脚本，可能修改软件源、重启 Docker 并中断容器。",
                );
                if confirm_docker_install(&self.theme, confirm)? {
                    host.enable_docker = true;
                    Ok(true)
                } else {
                    skip_docker(
                        ids,
                        manifests,
                        components,
                        skipped,
                        "未自动安装 Docker，跳过 Docker 实例及依赖它的插件",
                    );
                    Ok(false)
                }
            }
        }
    }
}

fn preferred_pair(dir: &Path) -> Result<(PathBuf, PathBuf)> {
    for (cert, key) in [("fullchain.pem", "privkey.pem"), ("cert.pem", "key.pem")] {
        let cert = dir.join(cert);
        let key = dir.join(key);
        let present = |path: &Path| -> Result<bool> {
            match fs::symlink_metadata(path) {
                Ok(_) => Ok(true),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
                Err(e) => Err(e).context("无法核实证书目录，请检查权限后重试"),
            }
        };
        if present(&cert)? && present(&key)? {
            ensure!(
                cert.is_file() && key.is_file(),
                "首选 PEM 对不是可读的常规文件，请修复证书目录后重试"
            );
            return Ok((cert, key));
        }
    }
    bail!("目录中未找到 fullchain.pem + privkey.pem 或 cert.pem + key.pem，请检查后重试")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::term::Theme;

    fn component(id: &str, kind: &str) -> Component {
        serde_json::from_value(serde_json::json!({"id":id,"kind":kind,"version":"1.0.0","path":"x","dependencies":[],"files":[]})).unwrap()
    }

    #[test]
    fn clean_root_after_uninstall_ignores_history_but_rechecks_installation_data() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let agent = install::Installation::new(platform::Service::new(
            &temp.path().join("agent"),
            "127.0.0.1:4941".parse()?,
            None,
            Transport::Https,
        )?);
        let panel_root = temp.path().join("panel");
        assert!(clean_root(&agent, &panel_root, false)?);

        fs::create_dir_all(agent.service.state().join("logs"))?;
        fs::create_dir_all(&agent.files.control)?;
        fs::create_dir_all(agent.files.root.join("bin"))?;
        fs::create_dir_all(&panel_root)?;
        assert!(clean_root(&agent, &panel_root, false)?);
        fs::write(agent.files.control.join("background.log"), b"history")?;
        let sentinel = panel_root.join("unrelated.txt");
        fs::write(&sentinel, b"keep")?;
        assert!(!clean_root(&agent, &panel_root, false)?);
        fs::write(panel_root.join("panel-owned.json"), b"1")?;
        state::write_settings(&panel_root.join(panel::SETTINGS), &panel_default())?;
        assert!(clean_root(&agent, &panel_root, true)?);

        fs::create_dir(panel_root.join("data"))?;
        fs::create_dir_all(panel_root.join("updater/results"))?;
        fs::write(panel_root.join("updater/results/old.json"), b"history")?;
        for path in [
            panel_root.join("data/panel.sqlite"),
            panel_root.join("data/panel.sqlite-wal"),
            panel_root
                .join("updater")
                .join(state::executable("gsm-panel-updater")),
            panel_root.join(state::executable(panel::ID)),
            agent.files.control.join("install.json"),
            agent.files.control.join("transaction.json"),
            agent.service.state().join("node-identity.json"),
            agent.files.binary(AGENT),
        ] {
            assert!(clean_root(&agent, &panel_root, true)?);
            fs::write(&path, b"existing")?;
            assert!(
                !clean_root(&agent, &panel_root, true)?,
                "{}",
                path.display()
            );
            assert_eq!(fs::read(&path)?, b"existing");
            fs::remove_file(path)?;
        }
        assert_eq!(fs::read(sentinel)?, b"keep");
        Ok(())
    }

    #[test]
    fn quick_modes_need_their_exact_signed_cores_and_custom_keeps_old_packages() -> Result<()> {
        let signature = archive::SignatureStatus::Verified("fixture".into());
        let agent = component(AGENT, "agent");
        let panel = component(panel::ID, "panel");
        Mode::Manager.require_components(std::slice::from_ref(&panel), &signature)?;
        Mode::Process.require_components(std::slice::from_ref(&agent), &signature)?;
        assert!(
            Mode::Manager
                .require_components(std::slice::from_ref(&agent), &signature)
                .is_err()
        );
        assert!(
            Mode::Process
                .require_components(std::slice::from_ref(&panel), &signature)
                .is_err()
        );
        assert!(
            Mode::Single
                .require_components(std::slice::from_ref(&panel), &signature)
                .is_err()
        );
        let all = [panel, agent];
        Mode::Single.require_components(&all, &signature)?;
        assert!(
            Mode::Single
                .require_components(&all, &archive::SignatureStatus::Absent)
                .is_err()
        );
        for mode in [Mode::Maintain, Mode::Custom] {
            mode.require_components(&[], &signature)?;
            assert!(!mode.quick());
        }
        Ok(())
    }

    #[test]
    fn network_presets_are_independent_and_process_addresses_are_hosts() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let mut panel = panel_default();
        assert_eq!(panel.listen, "[::]:2080".parse()?);
        #[cfg(windows)]
        assert!(platform::firewall::inbound(panel.listen));
        assert!(panel.tls_cert.is_none());
        assert!(panel.public_origin.is_none() && !panel.external_https);
        let base =
            platform::Service::new(temp.path(), "[::]:443".parse()?, None, Transport::Https)?
                .with_https_files(Some((temp.path().join("cert"), temp.path().join("key"))))?;
        for tls in [false, true] {
            panel.tls_cert = tls.then(|| temp.path().join("cert"));
            let single = quick_agent(&base, None)?;
            assert_eq!(single.listen(), "127.0.0.1:4941".parse()?);
            #[cfg(windows)]
            assert!(!platform::firewall::inbound(single.listen()));
            assert_eq!(single.transport(), Transport::Plaintext);
            assert!(!single.uses_external_tls());
            assert_eq!(panel.url().starts_with("https://"), tls);
        }
        for (host, endpoint) in [
            ("node.lan", "https://node.lan:4941"),
            ("192.0.2.1", "https://192.0.2.1:4941"),
            ("2001:db8::1", "https://[2001:db8::1]:4941"),
            ("[2001:db8::1]", "https://[2001:db8::1]:4941"),
        ] {
            let process = quick_agent(&base, Some(host))?;
            assert_eq!(process.listen(), "[::]:4941".parse()?);
            #[cfg(windows)]
            assert!(platform::firewall::inbound(process.listen()));
            assert_eq!(process.advertise(), Some(endpoint));
            assert_eq!(process.transport(), Transport::Https);
            assert!(!process.uses_external_tls());
        }
        for bad in [
            "",
            "::",
            "0.0.0.0",
            "localhost",
            "127.0.0.1",
            "[::1]",
            "http://node",
            "user@name",
            "node:443",
            "x?token=1",
        ] {
            assert!(process_endpoint(bad).is_err(), "{bad}");
        }
        Ok(())
    }

    #[test]
    fn declining_docker_skips_plugin_and_dependents_but_keeps_minecraft() {
        let list = [
            ("dependent", "steam.deployment"),
            ("steam.deployment", install::DOCKER_PLUGIN),
            ("minecraft.deployment", "network.egress"),
        ];
        let manifests = list
            .iter()
            .map(|(id, dep)| {
                (
                    id.to_string(),
                    Manifest {
                        plugin_id: id.to_string(),
                        dependencies: vec![gsm_plugin_manifest::Dependency {
                            id: dep.to_string(),
                            version_requirement: None,
                        }],
                        ..Default::default()
                    },
                )
            })
            .collect();
        let components = list.map(|(id, _)| component(id, "plugin"));
        let mut ids = BTreeSet::from([
            AGENT.to_owned(),
            "network.egress".into(),
            install::DOCKER_PLUGIN.into(),
        ]);
        ids.extend(list.map(|(id, _)| id.to_owned()));
        let mut skipped = BTreeMap::new();
        skip_docker(
            &mut ids,
            &manifests,
            &components.each_ref(),
            &mut skipped,
            "未自动安装 Docker",
        );
        assert!(!ids.contains(install::DOCKER_PLUGIN));
        assert_eq!(skipped.len(), 3);
        assert_eq!(skipped[install::DOCKER_PLUGIN], "未自动安装 Docker");
        assert!(skipped["steam.deployment"].contains(install::DOCKER_PLUGIN));
        assert!(skipped["dependent"].contains("steam.deployment"));
        assert!(ids.contains("minecraft.deployment"));
    }

    #[test]
    fn confirmation_is_once_default_yes_only_for_a_real_terminal() -> Result<()> {
        let mut theme = Theme::plain();
        assert!(!confirm_install(&theme, |_, _, _| panic!(
            "非终端不应询问"
        ))?);
        theme.terminal = true;
        for answer in [true, false] {
            let mut count = 0;
            let result = confirm_install(&theme, |_, _, default| {
                count += 1;
                assert!(default);
                Ok(answer)
            })?;
            assert_eq!(count, 1);
            assert_eq!(result, answer);
        }
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn docker_install_prompt_defaults_to_yes() -> Result<()> {
        let theme = Theme::plain();
        for answer in [true, false] {
            let mut count = 0;
            let result = confirm_docker_install(&theme, |_, prompt, default| {
                count += 1;
                assert!(prompt.contains("LinuxMirrors"));
                assert!(default);
                Ok(answer)
            })?;
            assert_eq!(count, 1);
            assert_eq!(result, answer);
        }
        Ok(())
    }

    #[test]
    fn broken_preferred_pair_never_silently_switches_to_alternative() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path();
        fs::write(path.join("cert.pem"), b"x")?;
        fs::write(path.join("key.pem"), b"x")?;
        assert_eq!(preferred_pair(path)?.0, path.join("cert.pem"));
        fs::write(path.join("fullchain.pem"), b"invalid")?;
        fs::write(path.join("privkey.pem"), b"invalid")?;
        assert_eq!(preferred_pair(path)?.0, path.join("fullchain.pem"));
        let broken = tempfile::tempdir()?;
        for name in ["cert.pem", "key.pem", "fullchain.pem"] {
            fs::write(broken.path().join(name), b"x")?;
        }
        fs::create_dir(broken.path().join("privkey.pem"))?;
        assert!(preferred_pair(broken.path()).is_err());
        Ok(())
    }

    #[test]
    fn retained_database_race_including_new_wal_is_detected_before_apply() -> Result<()> {
        let dir = tempfile::tempdir()?;
        fs::write(dir.path().join("panel.sqlite"), b"original")?;
        let baseline = database_snapshot(dir.path())?;
        assert_eq!(baseline, database_snapshot(dir.path())?);
        std::thread::scope(|scope| -> Result<()> {
            let (send, recv) = std::sync::mpsc::channel();
            let writer = scope.spawn(move || -> Result<()> {
                let path: PathBuf = recv.recv()?;
                fs::write(path.join("panel.sqlite-wal"), b"changed")?;
                Ok(())
            });
            assert!(confirm_install(
                &Theme {
                    terminal: true,
                    ..Theme::plain()
                },
                |_, _, _| {
                    send.send(dir.path().to_owned())?;
                    Ok(true)
                }
            )?);
            writer.join().unwrap()?;
            assert_ne!(baseline, database_snapshot(dir.path())?);
            Ok(())
        })
    }
}
