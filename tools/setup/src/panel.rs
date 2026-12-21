use crate::{
    archive::{Component, policy},
    install, panel_updater,
    platform::{self, panel as os},
    plugin_policy::{self, Target},
    state::{self, Build},
};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::{
    fs,
    io::{IsTerminal, Write},
    net::SocketAddr,
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
    thread,
    time::{Duration, Instant},
};

pub const ID: &str = "gsm-panel";
pub const LISTEN: &str = "127.0.0.1:2080";
pub const SETTINGS: &str = "settings.json";

pub struct Bootstrap {
    pub credentials: Option<Credentials>,
    pub multi_node: bool,
    pub retained: bool,
}

pub struct Credentials {
    username: String,
    password: String,
}

impl Credentials {
    pub fn username(&self) -> &str {
        &self.username
    }

    pub fn new(username: &str, password: String) -> Result<Self> {
        let username = validate_username(username)?;
        validate_password(&password)?;
        Ok(Self { username, password })
    }

    fn write_to(&self, mut pipe: impl Write) -> std::io::Result<()> {
        writeln!(pipe, "{}\n{}", self.username, self.password)
    }
}

pub fn validate_username(username: &str) -> Result<String> {
    let username = username.trim();
    ensure!(
        (1..=64).contains(&username.chars().count()) && !username.contains(['\n', '\r']),
        "管理员用户名去掉首尾空白后须为 1–64 个字符，不能换行，请重试"
    );
    Ok(username.to_owned())
}

pub fn validate_password(password: &str) -> Result<()> {
    ensure!(
        (12..=128).contains(&password.chars().count())
            && password.len() <= 512
            && !password.contains(['\n', '\r']),
        "管理员密码须为 12–128 个字符，最多 512 字节且不能换行，请重试"
    );
    Ok(())
}

pub fn has_database() -> Result<bool> {
    let data = child_path("data")?;
    Ok(os::owned()? && state::directory(&data)? && state::regular(&data.join("panel.sqlite"))?)
}

fn init_admin(bootstrap: &Bootstrap) -> Result<()> {
    ensure!(
        has_database()? == bootstrap.retained,
        "面板数据库状态已改变，未初始化管理员；请重新核对安装"
    );
    let mut command = os::command(&binary()?)?;
    command.args(["init-admin", "--if-needed"]);
    if bootstrap.multi_node {
        ensure!(
            !bootstrap.retained,
            "已有面板数据库不能套用管理节点首装设置"
        );
        command.arg("--multi-node");
    }
    let mut child = command
        .stdin(if bootstrap.credentials.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .context("无法启动受管面板管理员初始化命令，请检查安装后重试")?;
    let written = bootstrap
        .credentials
        .as_ref()
        .map(|login| login.write_to(child.stdin.take().expect("已创建私有输入管道")))
        .transpose();
    let output = child
        .wait_with_output()
        .context("无法确认管理员初始化结果，请核对保留的数据库后重试")?;
    // 已初始化库的 --if-needed 可以不读输入就成功退出，不能因断管把成功报成失败。
    if !output.status.success() {
        written.context("向受管面板写入管理员凭据失败，请核对面板版本与数据库后重试")?;
        let reason = String::from_utf8_lossy(&output.stderr);
        let reason = if let Some(login) = bootstrap.credentials.as_ref() {
            reason.replace(&login.password, "[已隐藏]")
        } else {
            reason.into_owned()
        };
        anyhow::bail!(
            "面板管理员初始化失败（{}）：{}。检查保留数据；若库尚未初始化，请重装时提前填写管理员凭据，不会覆盖已有管理员",
            output.status,
            crate::ui::term::visible(reason.trim())
        );
    }
    Ok(())
}

#[derive(Debug, Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Network {
    pub listen: SocketAddr,
    pub tls_cert: Option<PathBuf>,
    pub tls_key: Option<PathBuf>,
    pub external_https: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub public_origin: Option<String>,
}

impl Default for Network {
    fn default() -> Self {
        Self {
            listen: LISTEN.parse().expect("默认面板地址应有效"),
            tls_cert: None,
            tls_key: None,
            external_https: false,
            public_origin: None,
        }
    }
}

impl Network {
    fn validate(&self) -> Result<()> {
        ensure!(self.listen.port() != 0, "面板端口不能为 0");
        ensure!(
            self.tls_cert.is_some() == self.tls_key.is_some(),
            "原生 HTTPS 必须同时指定证书和私钥"
        );
        for path in [&self.tls_cert, &self.tls_key].into_iter().flatten() {
            ensure!(
                path.is_absolute()
                    && path
                        .to_str()
                        .is_some_and(|text| !text.chars().any(char::is_control)),
                "证书与私钥需使用无控制字符的绝对路径"
            );
        }
        Ok(())
    }

    fn check_network(&self, command: &mut Command) -> Result<()> {
        command.arg("check-network");
        // 旧面板可能忽略未知 JSON 字段，必须让它明确拒绝新参数。
        if self.public_origin.is_some() {
            command.arg("--public-origin");
        }
        let output = command
            .output()
            .context("无法运行面板网络预检，请核对执行权限后重试")?;
        if !output.status.success() {
            let reason = String::from_utf8_lossy(&output.stderr);
            let hint = if self.public_origin.is_some() {
                "若提示参数不受支持，请先更新面板再设置外部访问地址。否则请核对地址、传输模式及证书后重试"
            } else {
                "请核对面板网络设置、证书及读取权限后重试"
            };
            anyhow::bail!(
                "面板网络预检失败（{}）：{}。{hint}",
                output.status,
                crate::ui::term::visible(reason.trim())
            );
        }
        Ok(())
    }

    fn validate_change(&self, expected: &Network, next: &Network) -> Result<()> {
        ensure!(
            self == expected,
            "面板网络设置已被更改，未覆盖。请重新打开设置核对后重试"
        );
        next.validate()
    }

    pub fn url(&self) -> String {
        let mut address = self.listen;
        if address.ip().is_unspecified() {
            address.set_ip(if address.is_ipv4() {
                std::net::Ipv4Addr::LOCALHOST.into()
            } else {
                std::net::Ipv6Addr::LOCALHOST.into()
            });
        }
        format!(
            "{}://{address}/",
            if self.tls_cert.is_some() {
                "https"
            } else {
                "http"
            }
        )
    }
}

pub fn network() -> Result<Network> {
    let result = if os::owned()? {
        state::read::<Network>(&child_path(SETTINGS)?)?.unwrap_or_default()
    } else {
        Network::default()
    };
    result.validate()?;
    Ok(result)
}

pub fn reconfigure(expected: &Network, next: Network) -> Result<()> {
    let _lock = platform::installation_lock()?;
    ensure!(!pending()?, "请先恢复面板安装事务");
    panel_updater::ensure_idle()?;
    let build = record()?.context("尚未安装面板")?;
    let old = network()?;
    old.validate_change(expected, &next)?;
    if old == next {
        state::verify_digest(&binary()?, &build.build.digest)?;
        return Ok(());
    }
    verify_network_with_candidate(&build, &next)?;
    let running = os::pid()?.is_some();
    if running {
        os::stop()?;
    }
    let path = child_path(SETTINGS)?;
    let result = state::write_settings(&path, &next)
        .and_then(|()| if running { start_build(&build) } else { Ok(()) });
    if let Err(error) = result {
        os::stop()?;
        state::write_settings(&path, &old)?;
        if running {
            start_build(&build).context("新配置未生效，已恢复原配置但未能重新启动")?;
        }
        return Err(error).context("新配置未生效，已恢复原配置");
    }
    #[cfg(windows)]
    if old.listen != next.listen {
        platform::firewall::after_commit(Target::Panel, &os::root()?, next.listen, true);
    }
    status()
}

#[derive(Debug, Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Record {
    pub build: Build,
    schema: u32,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Update {
    old: Option<Record>,
    next: Record,
    running: bool,
    #[serde(default)]
    activate_standard: bool,
}

impl Record {
    fn validate(&self) -> Result<()> {
        ensure!(
            state::valid_digest(&self.build.digest)
                && self.schema > 0
                && !self.build.version.is_empty()
                && self.build.version.len() <= 100
                && !self.build.version.chars().any(char::is_control),
            "面板安装记录中的版本、摘要或数据库格式无效"
        );
        Ok(())
    }
}

fn child_path(name: &str) -> Result<PathBuf> {
    Ok(os::root()?.join(name))
}
fn binary() -> Result<PathBuf> {
    child_path(&state::executable(ID))
}
pub fn reset_admin_password() -> Result<()> {
    ensure!(
        std::io::stdin().is_terminal() && std::io::stdout().is_terminal(),
        "面板管理员密码恢复需要交互式终端；请从安装管理入口打开终端后重试"
    );
    let _lock = platform::installation_lock()?;
    ensure!(!pending()?, "请先恢复未完成的面板事务");
    let record = record()?.context("尚未安装受管面板");
    let record = record?;
    let executable = binary()?;
    state::verify_digest(&executable, &record.build.digest).context("受管面板程序摘要校验失败")?;
    let status = os::command(&executable)?
        .arg("reset-admin-password")
        .status()
        .context("无法启动面板管理员密码恢复命令")?;
    ensure!(
        status.success(),
        "面板未完成管理员密码恢复（退出码 {:?}）。若提示命令不受支持，请先通过新版统一安装入口更新面板；可重试，未报告成功",
        status.code()
    );
    Ok(())
}

pub fn register_local_node(input: &[u8]) -> Result<Output> {
    let executable = binary()?;
    let record = record()?.context("尚未安装受管面板")?;
    state::verify_digest(&executable, &record.build.digest).context("受管面板程序摘要校验失败")?;
    let mut child = os::command(&executable)?
        .arg("register-local-node")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("无法启动受管面板的本机节点登记命令")?;
    let Some(mut stdin) = child.stdin.take() else {
        let _ = child.kill();
        let _ = child.wait();
        return Err(anyhow::anyhow!("无法向面板登记命令提供标准输入"));
    };
    if let Err(error) = stdin.write_all(input) {
        drop(stdin);
        let _ = child.kill();
        let _ = child.wait();
        return Err(error).context("无法向面板登记命令写入节点接入信息");
    }
    drop(stdin);
    child
        .wait_with_output()
        .context("无法读取面板本机节点登记结果")
}
fn record_path() -> Result<PathBuf> {
    child_path("install.json")
}
fn update_path() -> Result<PathBuf> {
    child_path("transaction.json")
}
fn backup(record: &Record) -> Result<PathBuf> {
    child_path(&format!(
        "build-{}{}",
        record.build.digest,
        std::env::consts::EXE_SUFFIX
    ))
}

pub fn record() -> Result<Option<Record>> {
    if !os::owned()? {
        return Ok(None);
    }
    let found = state::read::<Record>(&record_path()?)?;
    if let Some(record) = &found {
        record.validate()?;
    }
    Ok(found)
}

fn pending_update() -> Result<Option<Update>> {
    if !os::owned()? {
        return Ok(None);
    }
    let found = state::read::<Update>(&update_path()?)?;
    if let Some(tx) = &found {
        tx.next.validate()?;
        if let Some(old) = &tx.old {
            old.validate()?;
            compatible(Some(old), &tx.next)?;
        }
        ensure!(
            tx.old.is_some() || !tx.running,
            "首次安装不能记录旧运行状态"
        );
    }
    Ok(found)
}

pub fn pending() -> Result<bool> {
    Ok(pending_update()?.is_some())
}

pub(super) fn compatible(old: Option<&Record>, next: &Record) -> Result<()> {
    if let Some(old) = old {
        ensure!(
            old.schema == next.schema,
            "候选数据库格式为 {}，已装格式为 {}；本入口只切换相同格式，未停止面板。请先备份并使用支持迁移的发行版",
            next.schema,
            old.schema
        );
    }
    Ok(())
}

pub fn candidate(component: &Component) -> Result<Record> {
    ensure!(
        component.id == ID && component.kind == "panel",
        "离线包未提供可安装的面板"
    );
    let result = Record {
        build: install::component_build(component)?,
        schema: component.panel_schema.context("面板清单缺少数据库格式")?,
    };
    result.validate()?;
    Ok(result)
}

fn verify_release_info(
    json: &[u8],
    expected: &Record,
    require_web_protocol: bool,
    signing_key_id: &str,
    require_standard: bool,
) -> Result<bool> {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Info {
        version: String,
        schema: u32,
        panel_upgrade_protocol: Option<u32>,
        plugin_signing_protocol: Option<u32>,
        plugin_signing_key_id: Option<String>,
        standard_deployment_protocol: Option<u32>,
        #[serde(default)]
        multi_node_bootstrap_protocol: serde_json::Value,
    }
    let info: Info = serde_json::from_slice(json).context("面板候选返回无效构建信息")?;
    ensure!(
        info.version == expected.build.version && info.schema == expected.schema,
        "面板程序的版本或数据库格式与清单不符"
    );
    ensure!(
        !require_web_protocol || info.panel_upgrade_protocol == Some(1),
        "候选面板不支持网页升级结果对账；请使用统一安装入口执行离线更新或回退"
    );
    ensure!(
        info.plugin_signing_protocol == Some(1)
            && info.plugin_signing_key_id.as_deref() == Some(signing_key_id),
        "候选面板缺少同一所有者的插件签名策略，未切换程序"
    );
    ensure!(
        !require_standard
            || info.standard_deployment_protocol
                == Some(crate::archive::policy::STANDARD_DEPLOYMENT_PROTOCOL),
        "候选面板不支持标准部署协议；请使用同批可信离线包选中兼容的面板本体"
    );
    Ok(info.multi_node_bootstrap_protocol.as_u64() == Some(1))
}

fn verify_metadata(
    path: &Path,
    expected: &Record,
    require_web_protocol: bool,
    require_standard: bool,
) -> Result<()> {
    state::verify_digest(path, &expected.build.digest)?;
    check_info(
        os::command(path)?,
        expected,
        require_web_protocol,
        require_standard,
        false,
    )
}

fn check_info(
    mut command: Command,
    expected: &Record,
    require_web_protocol: bool,
    require_standard: bool,
    multi_node: bool,
) -> Result<()> {
    let signing_key_id = crate::archive::release_key_id(&crate::archive::build_public_key()?);
    let result = command
        .arg("release-info")
        .output()
        .context("无法核对面板候选制品")?;
    ensure!(
        result.status.success(),
        "面板候选未通过静态检查：{}",
        String::from_utf8_lossy(&result.stderr).trim()
    );
    let supports_multi = verify_release_info(
        &result.stdout,
        expected,
        require_web_protocol,
        &signing_key_id,
        require_standard,
    )?;
    ensure!(
        !multi_node || supports_multi,
        "此包的面板未声明 multiNodeBootstrapProtocol: 1，无法首装多节点管理节点。请返回选择自定义，或另选支持该模式的签名包"
    );
    Ok(())
}

/// 只运行验签后的候选，不为预检创建安装目录、服务账号或数据库。
pub fn preflight(
    source: &Path,
    expected: &Record,
    network: &Network,
    standard: bool,
    multi_node: bool,
) -> Result<()> {
    compatible(record()?.as_ref(), expected)?;
    network.validate()?;
    let temp = tempfile::tempdir()?;
    let program = temp.path().join(state::executable(ID));
    state::publish_binary(source, &program, &expected.build.digest, false)?;
    let settings = temp.path().join(SETTINGS);
    state::write_settings(&settings, network)?;
    let probe = || -> Result<Command> {
        let mut command = Command::new(&program);
        #[cfg(target_os = "linux")]
        os::prepare_probe(&mut command, temp.path())?;
        command
            .current_dir(temp.path())
            .env("GSM_PANEL_DATA_DIR", temp.path())
            .env("GSM_PANEL_SETTINGS", &settings)
            .env_remove("GSM_PANEL_PUBLIC_ORIGIN")
            .stdin(Stdio::null());
        Ok(command)
    };
    check_info(probe()?, expected, false, standard, multi_node)?;
    network
        .check_network(&mut probe()?)
        .context("临时目录中的候选面板预检失败")
}

fn cache(src: &Path, build: &Record) -> Result<PathBuf> {
    let path = backup(build)?;
    if !state::regular(&path)? {
        state::publish_binary(src, &path, &build.build.digest, false)?;
    }
    state::verify_digest(&path, &build.build.digest)?;
    Ok(path)
}

fn install_binary(build: &Record) -> Result<()> {
    let dest = binary()?;
    if state::verify_digest(&dest, &build.build.digest).is_ok() {
        return Ok(());
    }
    let src = backup(build)?;
    state::publish_binary(&src, &dest, &build.build.digest, true)
}

fn clear_verified_backup(build: &Record) -> Result<()> {
    let path = backup(build)?;
    if state::regular(&path)? {
        state::verify_digest(&path, &build.build.digest)?;
        state::remove_file(&path)?;
    }
    Ok(())
}

fn finalize_update(tx: &Update) -> Result<()> {
    state::remove_file(&update_path()?)?;
    for build in std::iter::once(&tx.next).chain(&tx.old) {
        if let Err(error) = clear_verified_backup(build) {
            eprintln!("面板事务已收尾，但暂存副本清理失败：{error:#}");
        }
    }
    Ok(())
}

pub fn apply_locked(
    candidate: Record,
    source: &Path,
    initial_network: Option<Network>,
    deployment: plugin_policy::Options,
    bootstrap: Option<&Bootstrap>,
) -> Result<()> {
    panel_updater::ensure_idle()?;
    let root = os::root()?;
    let active = plugin_policy::standard(Target::Panel, &root)?;
    let activate = deployment.standard && !active;
    apply_locked_with_network(
        candidate,
        source,
        initial_network,
        bootstrap,
        false,
        active || activate,
        activate,
        || {
            if deployment.unsigned {
                plugin_policy::lock(Target::Panel, &root)?;
            }
            if !deployment.standard {
                panel_updater::deploy_locked()?;
            }
            Ok(())
        },
    )?;
    platform::sync_boot_after_install(Target::Panel, os::pid()?.is_some());
    Ok(())
}

pub(super) fn apply_locked_with(
    candidate: Record,
    source: &Path,
    require_running: bool,
    before_switch: impl FnOnce() -> Result<()>,
) -> Result<()> {
    require_plugin_mode()?;
    apply_locked_with_network(
        candidate,
        source,
        None,
        None,
        require_running,
        false,
        false,
        before_switch,
    )
}

fn apply_locked_with_network(
    candidate: Record,
    source: &Path,
    initial_network: Option<Network>,
    bootstrap: Option<&Bootstrap>,
    require_running: bool,
    standard: bool,
    activate_standard: bool,
    before_switch: impl FnOnce() -> Result<()>,
) -> Result<()> {
    ensure!(!pending()?, "面板有未完成事务，请先恢复");
    plugin_policy::panel_locked(&os::root()?)?;
    let old = record()?;
    ensure!(
        old.is_none() == bootstrap.is_some(),
        "面板安装状态发生变化，请重新选择组件"
    );
    compatible(old.as_ref(), &candidate)?;
    if old.as_ref() == Some(&candidate) {
        verify_metadata(&binary()?, &candidate, require_running, standard)?;
        os::prepare()?;
        before_switch()?;
        os::register()?;
        if activate_standard {
            activate_standard_mode(&candidate, &os::root()?)?;
        } else {
            println!(
                "面板已是同版本、同构建；未重启。如旧进程尚未加载新服务环境，请从「更新运行环境」确认重启。"
            );
        }
        return Ok(());
    }
    if let Some(old) = &old {
        state::verify_digest(&binary()?, &old.build.digest)?;
        if plugin_policy::standard(Target::Panel, &os::root()?)? {
            verify_metadata(&binary()?, old, false, true)?;
        }
    } else {
        ensure!(
            !state::regular(&binary()?)?,
            "存在没有安装记录的面板程序；不会覆盖"
        );
    }
    os::prepare()?;
    let running = old.is_some() && os::pid()?.is_some();
    ensure!(!require_running || running, "原面板已停止，未执行网页更新");
    let settings_path = child_path(SETTINGS)?;
    let original_settings = if state::regular(&settings_path)? {
        state::read::<Network>(&settings_path)?
    } else {
        None
    };
    if let Some(initial) = &initial_network {
        initial.validate()?;
    }
    let configured = match (old.is_none(), initial_network, original_settings.clone()) {
        (true, Some(initial), _) => {
            state::write_settings(&settings_path, &initial)?;
            initial
        }
        (_, _, Some(existing)) => existing,
        (_, _, None) => {
            let default = Network::default();
            state::write_settings(&settings_path, &default)?;
            default
        }
    };
    network()?;
    let staged = cache(source, &candidate)?;
    if let Err(error) = verify_metadata(&staged, &candidate, require_running, standard) {
        clear_verified_backup(&candidate)?;
        return Err(error);
    }
    if let Some(old) = &old {
        cache(&binary()?, old)?;
    }
    let tx = Update {
        old,
        next: candidate,
        running,
        activate_standard,
    };
    before_switch()?;
    panel_updater::write_json(&update_path()?, &tx, false, false)?;
    let outcome = (|| -> Result<()> {
        os::stop()?;
        if tx.activate_standard {
            panel_updater::ensure_idle()?;
            policy::set_standard_pending(&os::root()?)?;
        }
        install_binary(&tx.next)?;
        verify_network_with_candidate(&tx.next, &configured)?;
        os::register()?;
        if let Some(bootstrap) = bootstrap {
            init_admin(bootstrap)?;
        }
        if tx.running || tx.old.is_none() {
            start_build(&tx.next)?;
        }
        panel_updater::write_json(&record_path()?, &tx.next, false, true)?;
        Ok(())
    })();
    if let Err(error) = outcome {
        recover_locked().context(format!(
            "面板安装或更新失败（{error:#}），自动恢复未完成；请重开入口恢复"
        ))?;
        if tx.old.is_none() {
            match original_settings {
                Some(previous) => state::write_settings(&settings_path, &previous)
                    .context("面板首装失败；原设置未能恢复，请核查面板配置")?,
                None => state::remove_file(&settings_path)
                    .context("面板首装失败；临时设置未能清理，请重开入口恢复")?,
            }
        }
        return Err(error).context("面板未完成本次切换，已按安装记录恢复");
    }
    finish_committed(&tx)
        .context("面板覆盖已提交，但部署策略或清理尚未确认；请在管理菜单恢复原事务")?;
    println!(
        "面板 {} 已应用；{}。",
        tx.next.build.version,
        if tx.running || tx.old.is_none() {
            "已验证就绪"
        } else {
            "保持停止"
        }
    );
    Ok(())
}

pub fn recover() -> Result<()> {
    let _lock = platform::installation_lock()?;
    let local = recover_locked();
    let remote = panel_updater::recover_locked();
    local.and(remote)
}

pub fn recovery_pending() -> Result<bool> {
    Ok(pending()? || panel_updater::pending()?)
}

fn recovery_committed(current: Option<&Record>, tx: &Update) -> Result<bool> {
    if current == Some(&tx.next) {
        return Ok(true);
    }
    ensure!(
        current == tx.old.as_ref(),
        "面板记录与待恢复事务都不匹配；不会更改程序和数据"
    );
    Ok(false)
}

pub(super) fn recover_locked() -> Result<()> {
    let Some(tx) = pending_update()? else {
        return Ok(());
    };
    let current = record()?;
    if recovery_committed(current.as_ref(), &tx)? {
        state::verify_digest(&binary()?, &tx.next.build.digest)?;
        if tx.running || tx.old.is_none() {
            restore_running(&tx.next)?;
        }
        if tx.old.is_none() {
            platform::sync_boot_after_install(Target::Panel, true);
        }
        return finish_committed(&tx);
    }
    verify_known_binary(&tx)?;
    os::stop()?;
    if let Some(old) = &tx.old {
        install_binary(old)?;
        os::register()?;
    } else {
        os::unregister()?;
        state::remove_file(&binary()?)?;
    }
    if tx.activate_standard {
        policy::clear_standard_pending(&os::root()?)?;
    }
    if tx.running
        && let Some(old) = &tx.old
    {
        start_build(old)?;
    }
    finalize_update(&tx)
}

fn verify_known_binary(tx: &Update) -> Result<()> {
    let path = binary()?;
    if state::regular(&path)?
        && !tx
            .old
            .as_ref()
            .is_some_and(|old| state::verify_digest(&path, &old.build.digest).is_ok())
    {
        state::verify_digest(&path, &tx.next.build.digest)?;
    }
    Ok(())
}

#[derive(Debug, Clone)]
pub enum PanelState {
    Running { pid: u32 },
    Unready { pid: u32, reason: String },
    Stopped,
    Broken(String),
}

#[derive(Debug, Clone)]
pub struct PanelOverview {
    pub version: String,
    pub digest: String,
    pub root: PathBuf,
    pub network: Option<Network>,
    pub network_error: Option<String>,
    pub state: PanelState,
}

fn inspect_process(pid: Result<Option<u32>>, version: &str) -> PanelState {
    match pid {
        Err(error) => PanelState::Broken(format!("无法确认面板服务状态：{error:#}")),
        Ok(None) => PanelState::Stopped,
        Ok(Some(pid)) => match probe(pid, version) {
            Ok(()) => PanelState::Running { pid },
            Err(error) => PanelState::Unready {
                pid,
                reason: format!("{error:#}"),
            },
        },
    }
}

pub fn inspect() -> Result<Option<PanelOverview>> {
    let Some(record) = record()? else {
        return Ok(None);
    };
    let root = os::root()?;
    let (network, network_error) = match network() {
        Ok(net) => (Some(net), None),
        Err(err) => (None, Some(format!("{err:#}"))),
    };
    let state = match state::verify_digest(&binary()?, &record.build.digest)
        .context("安装记录存在，但面板载荷缺失或摘要不匹配")
    {
        Err(err) => PanelState::Broken(format!("{err:#}")),
        Ok(()) => inspect_process(os::pid(), &record.build.version),
    };
    Ok(Some(PanelOverview {
        version: record.build.version,
        digest: record.build.digest,
        root,
        network,
        network_error,
        state,
    }))
}

pub fn status() -> Result<()> {
    let Some(record) = record()? else {
        return Ok(());
    };
    state::verify_digest(&binary()?, &record.build.digest)
        .context("安装记录存在，但面板载荷缺失或摘要不匹配")?;
    let message = match os::pid()? {
        Some(pid) => match probe(pid, &record.build.version) {
            Ok(()) => format!("运行中，PID {pid}，{}", network()?.url()),
            Err(error) => format!("PID {pid} 已启动但未就绪：{error:#}"),
        },
        None => "已停止".into(),
    };
    println!(
        "面板 {}：{message}\nSHA-256：{}",
        record.build.version, record.build.digest
    );
    Ok(())
}

pub fn power(action: &str) -> Result<()> {
    let _lock = platform::installation_lock()?;
    ensure!(!pending()?, "请先恢复未完成的面板事务");
    panel_updater::ensure_idle()?;
    let build = record()?.context("尚未安装面板")?;
    match action {
        "start" => start_build(&build)?,
        "stop" => os::stop()?,
        "restart" => {
            state::verify_digest(&binary()?, &build.build.digest)?;
            os::stop()?;
            start_build(&build)?;
        }
        _ => anyhow::bail!("未知面板电源操作"),
    }
    platform::autostart(Target::Panel, action != "stop").context(if action == "stop" {
        "面板已停止，但开机自启撤销未确认；请核对权限后重试停止"
    } else {
        "面板已就绪，但开机自启未确认；请核对权限后重试启动"
    })?;
    status()
}

pub(super) fn require_plugin_mode() -> Result<()> {
    let root = os::root()?;
    ensure!(
        !plugin_policy::standard(Target::Panel, &root)?,
        "{}",
        policy::OFFLINE_UPDATE_REQUIRED
    );
    ensure!(
        !policy::pending_standard(&root)?,
        "面板标准部署尚在进行；请从本机安装入口恢复原事务"
    );
    Ok(())
}

fn commit_standard(root: &Path) -> Result<()> {
    #[cfg(target_os = "linux")]
    os::quiesce_updater(&panel_updater::directory()?)?;
    panel_updater::deploy_locked()?;
    plugin_policy::mark_standard(Target::Panel, root)
}

fn finish_committed(tx: &Update) -> Result<()> {
    if tx.activate_standard {
        let root = os::root()?;
        verify_metadata(&binary()?, &tx.next, false, true)?;
        commit_standard(&root)?;
        policy::clear_standard_pending(&root)?;
    }
    finalize_update(tx)
}

fn activate_standard_mode(build: &Record, root: &Path) -> Result<()> {
    verify_metadata(&binary()?, build, false, true)?;
    let running = os::pid()?.is_some();
    if running {
        os::stop()?;
    }
    let result = panel_updater::ensure_idle().and_then(|()| commit_standard(root));
    let resume = if running { start_build(build) } else { Ok(()) };
    match (result, resume) {
        (Ok(()), result) => result.context("标准部署已写入，但原面板进程未恢复；请从本机入口启动"),
        (Err(error), Ok(())) => Err(error),
        (Err(error), Err(resume)) => Err(error).context(format!("原面板进程也未恢复：{resume:#}")),
    }
}

pub fn refresh_runtime(deployment: plugin_policy::Options, restart_running: bool) -> Result<()> {
    let disable_unsigned = deployment.unsigned;
    let _lock = platform::installation_lock()?;
    ensure!(!pending()?, "请先恢复未完成的面板事务");
    panel_updater::ensure_idle()?;
    let build = record()?.context("尚未安装面板")?;
    let root = os::root()?;
    plugin_policy::panel_locked(&root)?;
    let standard = plugin_policy::standard(Target::Panel, &root)?;
    verify_metadata(&binary()?, &build, true, standard || deployment.standard)?;
    // 先核对归属和原运行状态；下方 prepare 才会同步已确认的自有单元。
    let pid = os::preview_pid()?;
    #[cfg(target_os = "linux")]
    if disable_unsigned
        && !restart_running
        && let Some(pid) = pid
    {
        ensure!(
            os::policy_environment_ready(pid)?,
            "原面板进程未加载受管锁路径；请确认仅重启面板后再配置部署锁"
        );
    }
    os::prepare()?;
    network()?;
    if !deployment.standard {
        panel_updater::deploy_locked()?;
    }
    os::register()?;
    if disable_unsigned {
        plugin_policy::lock(Target::Panel, &root)?;
    }
    if deployment.standard {
        activate_standard_mode(&build, &root)?;
    } else if pid.is_some() && restart_running {
        os::stop()?;
        start_build(&build)
            .context("面板程序和数据未更换，但运行环境生效后未能恢复原进程，请从本机入口启动")?;
    }
    #[cfg(target_os = "linux")]
    if disable_unsigned && let Some(pid) = os::pid()? {
        ensure!(
            os::policy_environment_ready(pid)?,
            "已写入部署锁，但未核实当前面板加载了受管策略路径"
        );
    }
    if pid.is_some() {
        platform::autostart(Target::Panel, true)?;
    }
    println!("已核对面板网页更新运行环境；只接受此安装器的受信所有者签名。");
    status()
}

pub fn remove(erase: bool) -> Result<()> {
    let _lock = platform::installation_lock()?;
    ensure!(!pending()?, "请先恢复未完成的面板事务");
    panel_updater::ensure_idle()?;
    let build = record()?.context("尚未安装面板")?;
    let path = binary()?;
    if state::regular(&path)? {
        state::verify_digest(&path, &build.build.digest)?;
    }
    #[cfg(windows)]
    platform::firewall::reconcile(Target::Panel, &os::root()?, None, false)
        .context("面板尚未卸载，防火墙清理未确认；请核对受管规则及管理员权限后重试卸载")?;
    os::stop()?;
    #[cfg(windows)]
    platform::boot::uninstall(Target::Panel)?;
    os::unregister()?;
    panel_updater::remove_locked()?;
    state::remove_file(&path)?;
    if erase {
        os::remove_data()?;
    }
    state::remove_file(&record_path()?)?;
    println!(
        "面板已卸载；{}。",
        if erase {
            "已清理面板数据"
        } else {
            "保留面板数据"
        }
    );
    Ok(())
}

pub(super) fn verify_running(build: &Record) -> Result<()> {
    state::verify_digest(&binary()?, &build.build.digest)?;
    let pid = os::pid()?.context("原面板进程未运行")?;
    probe(pid, &build.build.version).context("无法验证面板进程身份及就绪状态")
}

pub(super) fn restore_running(build: &Record) -> Result<()> {
    #[cfg(target_os = "linux")]
    {
        state::verify_digest(&binary()?, &build.build.digest)?;
        os::register()?;
    }
    if os::pid()?.is_none() {
        return start_build(build);
    }
    verify_running(build)
}

pub(super) fn start_build(build: &Record) -> Result<()> {
    state::verify_digest(&binary()?, &build.build.digest)?;
    os::register()?;
    os::start()?;
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let result = os::pid()?
            .context("面板进程未运行")
            .and_then(|pid| probe(pid, &build.build.version));
        if result.is_ok() {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return result.context("面板就绪检查超时，请检查监听端口和启动日志");
        }
        thread::sleep(Duration::from_millis(150));
    }
}

fn verify_network_with_candidate(build: &Record, network: &Network) -> Result<()> {
    let executable = binary()?;
    state::verify_digest(&executable, &build.build.digest)?;
    let mut command = os::command(&executable)?;
    let candidate = child_path("settings-candidate.json")?;
    state::write_settings(&candidate, network)?;
    let result = network.check_network(command.env("GSM_PANEL_SETTINGS", &candidate));
    state::remove_file(&candidate).context("面板网络预检完成，但候选设置清理失败")?;
    result
}

fn probe(pid: u32, version: &str) -> Result<()> {
    let result = os::command(&binary()?)?
        .args(["probe", &pid.to_string(), version])
        .output()?;
    ensure!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr).trim()
    );
    Ok(())
}

pub(super) fn clear_data(path: &Path) -> Result<()> {
    if state::directory(path)? {
        fs::remove_dir_all(path)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unsynced_service_is_reported_without_losing_the_panel() {
        let error = anyhow::anyhow!("面板 systemd 尚未同步；请使用菜单「更新运行环境」");
        assert!(
            matches!(inspect_process(Err(error), "1"), PanelState::Broken(reason)
            if reason.contains("更新运行环境"))
        );
        assert!(matches!(
            inspect_process(Ok(None), "1"),
            PanelState::Stopped
        ));
    }

    #[test]
    fn public_origin_round_trips_and_clearing_restores_legacy_settings() -> Result<()> {
        let legacy = serde_json::json!({"listen": LISTEN, "tlsCert": null, "tlsKey": null, "externalHttps": true});
        let mut network: Network = serde_json::from_value(legacy.clone())?;
        assert_eq!(network.public_origin, None);
        let origin = "https://panel.example.com:8443";
        network.public_origin = Some(origin.into());
        let temp = tempfile::tempdir()?;
        let path = temp.path().join(SETTINGS);
        state::write_settings(&path, &network)?;
        assert_eq!(
            state::read::<serde_json::Value>(&path)?.unwrap()["publicOrigin"],
            origin
        );
        let mut saved = state::read::<Network>(&path)?.unwrap();
        assert_eq!(saved, network);
        assert_eq!(saved.url(), format!("http://{LISTEN}/"));
        saved.public_origin = None;
        assert_eq!(serde_json::to_value(saved)?, legacy);
        Ok(())
    }

    #[test]
    fn public_origin_requires_explicit_probe_support() -> Result<()> {
        // 测试程序的 --list 允许位置参数，但会像旧面板一样拒绝未知选项。
        let executable = std::env::current_exe()?;
        let mut network = Network::default();
        let mut legacy = Command::new(&executable);
        network.check_network(legacy.arg("--list"))?;
        assert!(legacy.get_args().eq(["--list", "check-network"]));
        network.public_origin = Some("http://panel.example.com".into());
        let mut unsupported = Command::new(executable);
        let error = network
            .check_network(unsupported.arg("--list"))
            .unwrap_err();
        assert!(
            unsupported
                .get_args()
                .eq(["--list", "check-network", "--public-origin"])
        );
        assert!(error.to_string().contains("先更新面板"));
        Ok(())
    }

    #[test]
    fn concurrent_network_edits_do_not_overwrite_a_new_origin() {
        use std::sync::{Barrier, Mutex};
        let settings = Mutex::new(Network::default());
        let ready = Barrier::new(2);
        let edit = |origin: &str| {
            let expected = settings.lock().unwrap().clone();
            let mut next = expected.clone();
            next.public_origin = Some(origin.into());
            ready.wait();
            let mut current = settings.lock().unwrap();
            current.validate_change(&expected, &next)?;
            *current = next;
            Ok::<_, anyhow::Error>(origin.to_string())
        };
        thread::scope(|scope| {
            let first = scope.spawn(|| edit("http://one.example.com"));
            let second = edit("http://two.example.com");
            let results = [first.join().unwrap(), second];
            assert_eq!(results.iter().filter(|r| r.is_ok()).count(), 1);
            assert_eq!(
                settings.lock().unwrap().public_origin,
                results.into_iter().find_map(Result::ok)
            );
        });
    }

    fn build(version: &str, schema: u32) -> Record {
        Record {
            build: Build {
                version: version.into(),
                digest: "a".repeat(64),
            },
            schema,
        }
    }

    #[test]
    fn bootstrap_protocol_is_optional_but_only_integer_one_enables_manager() -> Result<()> {
        let key = "ab".repeat(32);
        let candidate = build("1", 2);
        let mut info = serde_json::json!({"version":"1","schema":2,"pluginSigningProtocol":1,"pluginSigningKeyId":key});
        let supported = |info: &serde_json::Value| {
            verify_release_info(&serde_json::to_vec(info)?, &candidate, false, &key, false)
        };
        assert!(!supported(&info)?);
        for value in [
            serde_json::json!(0),
            serde_json::json!(2),
            serde_json::json!("1"),
            serde_json::Value::Null,
        ] {
            info["multiNodeBootstrapProtocol"] = value;
            assert!(!supported(&info)?);
        }
        info["multiNodeBootstrapProtocol"] = 1.into();
        assert!(supported(&info)?);
        Ok(())
    }

    #[test]
    fn private_admin_protocol_preserves_whitespace_and_rejects_bad_frames() -> Result<()> {
        let login = Credentials::new("  管理员  ", "  password  ".into())?;
        let mut pipe = Vec::new();
        login.write_to(&mut pipe)?;
        assert_eq!(pipe, "管理员\n  password  \n".as_bytes());
        Credentials::new(&"用".repeat(64), "🗝".repeat(128))?;
        for name in [" ", "a\nb", "a\rb", &"x".repeat(65)] {
            assert!(Credentials::new(name, "x".repeat(12)).is_err());
        }
        for password in [
            "x".repeat(11),
            "x".repeat(129),
            "12345678\n12345678".into(),
            "123456789012\r".into(),
        ] {
            assert!(Credentials::new("u", password).is_err());
        }
        Ok(())
    }

    #[test]
    fn changed_schema_never_switches_and_same_schema_can_recover() -> Result<()> {
        let old = build("1", 1);
        let next = build("2", 1);
        assert!(compatible(Some(&old), &build("2", 2)).is_err());
        compatible(Some(&old), &next)?;
        let tx = Update {
            old: Some(old.clone()),
            next: next.clone(),
            running: true,
            activate_standard: false,
        };
        assert!(!recovery_committed(Some(&old), &tx)?);
        assert!(recovery_committed(Some(&next), &tx)?);
        assert!(recovery_committed(Some(&build("3", 1)), &tx).is_err());
        assert!(recovery_committed(None, &tx).is_err());
        Ok(())
    }

    #[test]
    fn panel_candidate_requires_same_owner_and_cannot_downgrade_signing() -> Result<()> {
        let candidate = build("1", 2);
        let key = "ab".repeat(32);
        let legacy = br#"{"version":"1","schema":2,"panelUpgradeProtocol":1}"#;
        assert!(verify_release_info(legacy, &candidate, false, &key, false).is_err());
        assert!(verify_release_info(legacy, &candidate, true, &key, false).is_err());
        let mut info = serde_json::json!({"version":"1","schema":2,"panelUpgradeProtocol":1,
            "pluginSigningProtocol":1,"pluginSigningKeyId":key});
        verify_release_info(&serde_json::to_vec(&info)?, &candidate, true, &key, false)?;
        assert!(
            verify_release_info(&serde_json::to_vec(&info)?, &candidate, true, &key, true).is_err()
        );
        info["standardDeploymentProtocol"] = 1.into();
        verify_release_info(&serde_json::to_vec(&info)?, &candidate, true, &key, true)?;
        assert!(
            verify_release_info(
                &serde_json::to_vec(&info)?,
                &candidate,
                false,
                &"cd".repeat(32),
                true
            )
            .is_err()
        );
        info["panelUpgradeProtocol"] = 2.into();
        assert!(
            verify_release_info(&serde_json::to_vec(&info)?, &candidate, true, &key, true).is_err()
        );
        info["schema"] = 3.into();
        assert!(
            verify_release_info(&serde_json::to_vec(&info)?, &candidate, false, &key, true)
                .is_err()
        );
        Ok(())
    }
}
