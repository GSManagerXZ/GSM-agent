use super::*;
use anyhow::bail;

#[path = "linux/clients.rs"]
mod clients;
#[path = "linux/panel.rs"]
pub(crate) mod panel;
pub(super) use clients::stop_clients;
#[path = "linux/file_acl.rs"]
mod file_acl;
#[path = "linux/file_manager.rs"]
pub(crate) mod file_manager;
#[path = "linux/runner.rs"]
mod runner;
#[path = "linux/runner_delegation.rs"]
pub(super) mod runner_delegation;
#[path = "linux/docker.rs"]
pub(crate) mod docker;
#[path = "linux/runtime.rs"]
pub(super) mod runtime;
use std::{
    os::unix::{
        ffi::OsStrExt,
        fs::{DirBuilderExt, MetadataExt, PermissionsExt},
        process::CommandExt,
    },
    process::Output,
};

const NAME: &str = "gsm-agent.service";
const USER: &str = "_gsm_agent";
const HOME: &str = "/nonexistent/gsm-agent";
const NOLOGIN: &str = "/usr/sbin/nologin";
const ANCHOR: &str = "/etc/gsm-agent-setup/registration.json";
const UNIT: &str = "/etc/systemd/system/gsm-agent.service";
const WANTS: &str = "/etc/systemd/system/multi-user.target.wants";
const MARKER: &str = "# GSM setup registration: ";
const FILE_BUNDLE_HOLD: &str = "/etc/gsm-agent-setup/file-bundle-hold.json";
const FILE_BUNDLE_CONDITION: &str =
    "ConditionPathExists=!/etc/gsm-agent-setup/file-bundle-hold.json\n";

pub(super) fn default_root() -> Result<PathBuf> {
    Ok(PathBuf::from("/opt/GSManager"))
}
pub(super) fn is_admin() -> Result<bool> {
    Ok(unsafe { libc::geteuid() } == 0)
}
fn require_admin() -> Result<()> {
    ensure!(is_admin()?, "管理 systemd 后台服务需要 root 权限");
    Ok(())
}
pub type InstallationLock = fs::File;
pub(super) fn installation_lock() -> Result<InstallationLock> {
    require_admin()?;
    let directory = Path::new(ANCHOR).parent().unwrap();
    create_dir(directory, 0o755)?;
    // 锁住固定的保护目录，卸载只清理记录。不能用安装根里会被删除重建的锁文件。
    let lock = fs::File::open(directory)?;
    lock.lock().context("无法锁定本机安装事务")?;
    Ok(lock)
}

fn tool(name: &str) -> Result<PathBuf> {
    ["/usr/bin", "/usr/sbin", "/bin", "/sbin"]
        .iter()
        .map(|base| Path::new(base).join(name))
        .find(|path| path.is_file())
        .with_context(|| format!("缺少系统命令 {name}，无法完成后台服务操作"))
}

fn invoke(name: &str, args: &[&str]) -> Result<Output> {
    Command::new(tool(name)?)
        .env_clear()
        .env("PATH", "/usr/sbin:/usr/bin:/sbin:/bin")
        .env("LC_ALL", "C")
        .args(args)
        .stdin(Stdio::null())
        .output()
        .with_context(|| format!("无法执行 {name}"))
}
fn checked(name: &str, args: &[&str]) -> Result<Output> {
    let out = invoke(name, args)?;
    ensure!(
        out.status.success(),
        "{name} {} 执行失败（{}）：{}",
        args.join(" "),
        out.status,
        String::from_utf8_lossy(&out.stderr).trim()
    );
    Ok(out)
}

fn manager() -> Result<()> {
    ensure!(
        Path::new("/run/systemd/system").is_dir(),
        "没有可用的系统级 systemd，不能安装后台服务"
    );
    Ok(())
}
fn systemctl(args: &[&str]) -> Result<Output> {
    manager()?;
    checked("systemctl", args)
}

fn verify_dir(path: &Path) -> Result<()> {
    for item in path.ancestors() {
        let meta = fs::symlink_metadata(item)
            .with_context(|| format!("无法核对安装目录 {}", item.display()))?;
        ensure!(
            meta.is_dir() && meta.uid() == 0 && meta.mode() & 0o022 == 0,
            "{} 不是受 root 保护的常规目录：拒绝链接、非 root 所有或其他账户可写的安装位置",
            item.display()
        );
    }
    Ok(())
}

fn create_dir(path: &Path, mode: u32) -> Result<()> {
    verify_dir(path.parent().context("目录没有父级")?)?;
    match fs::DirBuilder::new().mode(mode).create(path) {
        Ok(()) => fs::set_permissions(path, fs::Permissions::from_mode(mode))?,
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => (),
        Err(error) => {
            return Err(error).with_context(|| format!("无法创建目录 {}", path.display()));
        }
    }
    verify_dir(path)
}

fn controlled_file(path: &Path) -> Result<bool> {
    verify_dir(path.parent().context("文件没有父级")?)?;
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            ensure!(
                meta.is_file() && meta.uid() == 0 && meta.mode() & 0o022 == 0 && meta.nlink() == 1,
                "{} 必须是受 root 保护且无其他链接的常规文件",
                path.display()
            );
            Ok(true)
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.into()),
    }
}

fn account(create: bool) -> Result<(u32, u32)> {
    system_account(USER, HOME, create)
}

fn system_account(user: &str, home: &str, create: bool) -> Result<(u32, u32)> {
    let local = || -> Result<Option<(u32, u32)>> {
        for line in fs::read_to_string("/etc/passwd")?.lines() {
            let fields: Vec<_> = line.split(':').collect();
            if fields.first().copied() != Some(user) {
                continue;
            }
            ensure!(
                fields.len() == 7 && fields[5] == home && fields[6] == NOLOGIN,
                "同名系统账号 {user} 不是安装器的专用账号；拒绝接管"
            );
            let uid = fields[2].parse::<u32>()?;
            let gid = fields[3].parse::<u32>()?;
            ensure!(uid != 0 && gid != 0, "服务账号不能使用 root UID/GID");
            let groups = fs::read_to_string("/etc/group")?;
            ensure!(
                groups.lines().any(|line| {
                    let parts: Vec<_> = line.split(':').collect();
                    parts.len() == 4
                        && parts[0] == user
                        && parts[2].parse() == Ok(gid)
                        && parts[3].is_empty()
                }) && !groups.lines().any(|line| line
                    .split(':')
                    .nth(3)
                    .is_some_and(|members| members.split(',').any(|name| name == user))),
                "服务账号须使用独立主组且没有额外本地组"
            );
            ensure!(
                fs::read_to_string("/etc/shadow")?.lines().any(|line| {
                    let mut parts = line.split(':');
                    parts.next() == Some(user)
                        && parts
                            .next()
                            .is_some_and(|password| password.starts_with(['!', '*']))
                }),
                "服务系统账号未锁定密码"
            );
            return Ok(Some((uid, gid)));
        }
        Ok(None)
    };
    if let Some(ids) = local()? {
        return Ok(ids);
    }
    ensure!(create, "专用系统账号 {user} 不存在，请修复安装");
    ensure!(
        Path::new(NOLOGIN).is_file(),
        "缺少 {NOLOGIN}，不能安全配置专用服务账号"
    );
    checked(
        "useradd",
        &[
            "--system",
            "--user-group",
            "--no-create-home",
            "--home-dir",
            home,
            "--shell",
            NOLOGIN,
            user,
        ],
    )?;
    local()?.context("创建后仍无法验证专用系统账号")
}

pub(super) fn prepare_root(service: &Service) -> Result<()> {
    require_admin()?;
    manager()?;
    let previous = anchor()?;
    ensure!(
        previous
            .as_ref()
            .is_none_or(|old| old.root() == service.root()),
        "另一个安装位置已有系统登记"
    );
    ensure!(
        unit_registration(previous.as_ref())?.is_some()
            || properties()?
                .get("LoadState")
                .is_some_and(|value| value == "not-found"),
        "同名 systemd 服务由其他来源登记，拒绝接管"
    );
    if previous.is_none() {
        ensure!(
            !wants_link(NAME)?,
            "存在先前并非本安装器登记的同名开机启动链接，拒绝接管"
        );
    }
    create_dir(service.root(), 0o755)?;
    create_dir(&service.root().join("bin"), 0o755)?;
    create_dir(&service.management(), 0o711)?;
    let state = service.state();
    let provision = match fs::symlink_metadata(&state) {
        Ok(_) => false,
        Err(error) if error.kind() == io::ErrorKind::NotFound => true,
        Err(error) => return Err(error).context("无法核对既有状态目录"),
    };
    let (uid, gid) = account(provision)
        .context("若旧状态仍存在，须先恢复其原专用服务账号；安装器不会改写既有状态所有者")?;
    match fs::DirBuilder::new().mode(0o700).create(&state) {
        Ok(()) => {
            std::os::unix::fs::chown(&state, Some(uid), Some(gid))?;
            fs::set_permissions(&state, fs::Permissions::from_mode(0o700))?;
        }
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => (),
        Err(error) => return Err(error).context("无法建立服务专用状态目录"),
    }
    verify_state(service, uid, gid)?;
    account_access(uid, gid, "-x", service.root())?;
    account_access(uid, gid, "-x", &service.management())?;
    remember(service)?;
    upgrade_agent_unit(service)?;
    runner::ensure_registered(service, runner::Runner::Pty, false)?;
    Ok(())
}
fn account_access(uid: u32, gid: u32, flag: &str, path: &Path) -> Result<()> {
    let passed = Command::new(tool("test")?)
        .uid(uid)
        .gid(gid)
        .env_clear()
        .arg(flag)
        .arg(path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()?;
    ensure!(
        passed.success(),
        "专用服务账号 {USER} 无法访问 {}；请选择可穿越且受 root 保护的安装位置，不会修改父目录权限",
        path.display()
    );
    Ok(())
}
pub(super) fn updater_state_owner(service: &Service) -> Result<(u32, u32)> {
    let (uid, gid) = account(false)?;
    verify_state(service, uid, gid)?;
    Ok((uid, gid))
}

fn verify_state(service: &Service, uid: u32, gid: u32) -> Result<()> {
    verify_dir(service.root())?;
    let meta = fs::symlink_metadata(service.state())?;
    ensure!(
        meta.is_dir() && meta.uid() == uid && meta.gid() == gid && meta.mode() & 0o777 == 0o700,
        "状态目录须归专用服务账号所有且权限为 0700，不能接管其他账户目录或链接"
    );
    Ok(())
}

pub(super) fn prepare_staging(service: &Service, path: &Path) -> Result<()> {
    require_admin()?;
    verify_dir(&service.management())?;
    verify_dir(path)?;
    let (_, gid) = account(false)?;
    std::os::unix::fs::chown(path, None, Some(gid))?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o750))?;
    Ok(())
}

fn anchor() -> Result<Option<Service>> {
    let path = Path::new(ANCHOR);
    let directory = path.parent().unwrap();
    match fs::symlink_metadata(directory) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        other => {
            other?;
        }
    }
    if !controlled_file(path)? {
        return Ok(None);
    }
    read_anchor(path)
}
pub(super) fn remember(service: &Service) -> Result<()> {
    let path = Path::new(ANCHOR);
    create_dir(path.parent().unwrap(), 0o755)?;
    if let Some(old) = anchor()? {
        ensure!(old.root() == service.root(), "不同安装位置已有系统登记");
        return Ok(());
    }
    write_anchor(path, service)?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o644))?;
    fs::File::open(path.parent().unwrap())?.sync_all()?;
    Ok(())
}
fn check_native_owner_registration(service: &Service) -> Result<()> {
    require_admin()?;
    ensure!(
        anchor()?.is_some_and(|old| old.root() == service.root()),
        "原生 Runner 没有匹配的安装登记"
    );
    Ok(())
}

pub(super) fn prepare_plugin_owner(service: &Service, id: &str, enabled: bool) -> Result<()> {
    if id == "process.native" {
        check_native_owner_registration(service)?;
        let delegate = runner_delegation::plan(enabled)?.delegate;
        runner::ensure_registered(service, runner::Runner::Native, delegate)?;
    }
    Ok(())
}

pub(super) fn configure_native_delegation(
    service: &Service,
    delegate: bool,
) -> Result<NativeDelegationStatus> {
    check_native_owner_registration(service)?;
    runner::configure_delegation(service, delegate)
}

pub(super) fn pause_runners(service: &Service) -> Result<()> {
    require_admin()?;
    runner::pause(service, runner::Runner::Pty)?;
    runner::pause(service, runner::Runner::Native)
}

pub(super) fn resume_pty(service: &Service) -> Result<()> {
    runner::ensure_registered(service, runner::Runner::Pty, false)
}

pub(super) fn remove_plugin_owner(service: &Service, id: &str) -> Result<()> {
    if id == "process.native" {
        require_admin()?;
        ensure!(
            anchor()?.is_some_and(|old| old.root() == service.root()),
            "原生 Runner 没有匹配的安装登记"
        );
        runner::unregister(service, runner::Runner::Native)?;
    }
    Ok(())
}

pub(super) fn forget(service: &Service) -> Result<()> {
    require_admin()?;
    runner::unregister(service, runner::Runner::Pty)?;
    if let Some(old) = anchor()? {
        ensure!(
            old.root() == service.root(),
            "拒绝清除其他安装位置的系统登记"
        );
        remove_dangling_wants(service)?;
        fs::remove_file(ANCHOR)?;
        fs::File::open(Path::new(ANCHOR).parent().unwrap())?.sync_all()?;
    }
    // 专用账号保留：安装器没有遍历所有磁盘核实 UID 引用，不能允许该 UID 被其他账户重用。
    if account(false).is_ok() {
        println!(
            "保留已锁定的专用系统账号 {USER}：未扫描其他磁盘和保留的数据，避免其 UID 被其他账户重用。"
        );
    }
    Ok(())
}

fn quote_systemd(arg: &std::ffi::OsStr) -> String {
    // systemd 先解码转义后展开 specifier；双写 % 并对整条 ExecStart 禁止环境变量替换。
    let mut out = String::from("\"");
    for &byte in arg.as_bytes() {
        match byte {
            b'%' => out.push_str("%%"),
            b'!'
            | b'+'
            | b'-'
            | b'.'
            | b'/'
            | b':'
            | b'0'..=b'9'
            | b'A'..=b'Z'
            | b'_'
            | b'a'..=b'z' => out.push(byte.into()),
            _ => out.push_str(&format!("\\x{byte:02x}")),
        }
    }
    out.push('"');
    out
}
fn unit(service: &Service) -> Result<String> {
    render_agent_unit(service, true, false)
}
fn legacy_unit(service: &Service) -> Result<String> {
    render_agent_unit(service, false, false)
}
fn render_agent_unit(
    service: &Service,
    terminal_activation: bool,
    docker_access: bool,
) -> Result<String> {
    let exe = std::ffi::OsString::from(format!(":{}", service.agent().display()));
    let mut command = quote_systemd(&exe);
    for arg in service.serve_arguments() {
        command.push(' ');
        command.push_str(&quote_systemd(&arg));
    }
    let environment = if terminal_activation {
        "Environment=GSM_TERMINAL_ACTIVATION=systemd\n"
    } else {
        ""
    };
    let groups = if docker_access {
        runtime::DOCKER_DIRECTIVE
    } else {
        ""
    };
    Ok(format!(
        "{MARKER}{}\n[Unit]\nDescription=GSManager Agent\nAfter=network.target\n\n[Service]\nType=exec\nUser={USER}\nGroup={USER}\n{groups}UMask=0077\nNoNewPrivileges=yes\nCapabilityBoundingSet=\nAmbientCapabilities=\n{environment}ExecStart={command}\nKillMode=mixed\nTimeoutStartSec=30s\nTimeoutStopSec=30s\n\n[Install]\nWantedBy=multi-user.target\n",
        serde_json::to_string(service)?
    ))
}

fn gated_agent_unit(text: &str, gated: bool) -> String {
    if gated {
        text.replacen("[Unit]\n", &format!("[Unit]\n{FILE_BUNDLE_CONDITION}"), 1)
    } else {
        text.to_owned()
    }
}

fn gate_enabled(content: &str) -> bool {
    content
        .lines()
        .any(|line| line == FILE_BUNDLE_CONDITION.trim_end())
}

pub(crate) fn file_bundle_gate_supported(service: &Service) -> Result<bool> {
    Ok(owned(service)?.is_some() && gate_enabled(&fs::read_to_string(UNIT)?))
}

pub(crate) fn deploy_file_bundle_gate(service: &Service, enable: bool) -> Result<()> {
    ensure!(owned(service)?.is_some(), "缺少可核验的 Agent 管理服务登记");
    ensure!(
        !controlled_file(Path::new(FILE_BUNDLE_HOLD))?,
        "文件组合更新尚未收尾，不能改写启动门闩"
    );
    let previous = fs::read_to_string(UNIT)?;
    if gate_enabled(&previous) == enable {
        return Ok(());
    }
    let next = render_agent_unit(service, true, has_docker_directive(&previous, service)?)?;
    replace_unit_content(&gated_agent_unit(&next, enable))?;
    if let Err(error) = systemctl(&["daemon-reload"]).and_then(|_| owned(service).map(|_| ())) {
        replace_unit_content(&previous)?;
        systemctl(&["daemon-reload"])?;
        return Err(error).context("文件组合服务启动门闩部署失败，已恢复原服务单元");
    }
    Ok(())
}

pub(crate) fn file_bundle_hold(service: &Service, task: &str, hold: bool) -> Result<()> {
    ensure!(
        file_bundle_gate_supported(service)?,
        "本机未加载受管文件组合启动门闩"
    );
    let path = Path::new(FILE_BUNDLE_HOLD);
    if controlled_file(path)? {
        let current = crate::state::read::<String>(path)?.context("启动门闩记录丢失")?;
        ensure!(current == task, "启动门闩属于另一维护任务");
    } else if hold {
        crate::state::write(path, &task)?;
    }
    if !hold {
        crate::state::remove_file(path)?;
    }
    fs::File::open(path.parent().unwrap())?.sync_all()?;
    Ok(())
}

fn upgrade_agent_unit(service: &Service) -> Result<()> {
    let path = Path::new(UNIT);
    if !controlled_file(path)? {
        return Ok(());
    }
    let previous = fs::read_to_string(path)?;
    parse_unit_registration(&previous, service)?;
    let docker = has_docker_directive(&previous, service)?;
    let next = gated_agent_unit(
        &render_agent_unit(service, true, docker)?,
        gate_enabled(&previous),
    );
    if previous == next {
        return Ok(());
    }
    let info = properties()?;
    ensure!(
        info.get("LoadState").is_some_and(|value| value == "loaded")
            && info.get("FragmentPath").is_some_and(|value| value == UNIT)
            && info.get("DropInPaths").is_none_or(String::is_empty)
            && info
                .get("NeedDaemonReload")
                .is_some_and(|value| value == "no"),
        "无法安全迁移旧 Agent 单元；systemd 加载状态与本机登记不匹配"
    );
    replace_unit_content(&next)?;
    if let Err(error) = systemctl(&["daemon-reload"]).and_then(|_| owned(service).map(|_| ())) {
        replace_unit_content(&previous).context("迁移失败且恢复旧 Agent 单元内容失败")?;
        systemctl(&["daemon-reload"]).context("迁移失败且旧 Agent 单元恢复后无法重新加载")?;
        return Err(error).context("升级 Agent 单元运行方式标记失败；已恢复原单元");
    }
    Ok(())
}

fn replace_unit_content(content: &str) -> Result<()> {
    use std::io::Write;
    let mut file = tempfile::NamedTempFile::new_in(Path::new(UNIT).parent().unwrap())?;
    file.write_all(content.as_bytes())?;
    file.as_file()
        .set_permissions(fs::Permissions::from_mode(0o644))?;
    file.as_file().sync_all()?;
    file.persist(UNIT)?;
    fs::File::open(Path::new(UNIT).parent().unwrap())?.sync_all()?;
    Ok(())
}

fn unit_registration(old: Option<&Service>) -> Result<Option<Service>> {
    let path = Path::new(UNIT);
    if !controlled_file(path)? {
        return Ok(None);
    }
    let old = old.context("同名 systemd 服务已存在，但没有本安装器的登记；拒绝接管")?;
    let bytes = fs::read_to_string(path)?;
    Ok(Some(parse_unit_registration(&bytes, old)?))
}

fn parse_unit_registration(bytes: &str, old: &Service) -> Result<Service> {
    let line = bytes
        .lines()
        .next()
        .and_then(|line| line.strip_prefix(MARKER))
        .context("同名 systemd 服务不是本安装器管理的服务")?;
    let record: Service = serde_json::from_str(line).context("systemd 服务登记损坏")?;
    let record = record.validated()?;
    ensure!(
        old.root() == record.root(),
        "systemd 服务的安装位置与登记不符"
    );
    has_docker_directive(bytes, &record)?;
    Ok(record)
}

fn has_docker_directive(bytes: &str, service: &Service) -> Result<bool> {
    let gated = gate_enabled(bytes);
    if bytes == gated_agent_unit(&render_agent_unit(service, true, true)?, gated) {
        return Ok(true);
    }
    ensure!(
        bytes == gated_agent_unit(&unit(service)?, gated)
            || (!gated && bytes == legacy_unit(service)?),
        "systemd 服务命令、账户或登记与安装器记录不符；拒绝接管"
    );
    Ok(false)
}

fn registered_docker(service: &Service) -> Result<bool> {
    let bytes = fs::read_to_string(UNIT)?;
    ensure!(
        &parse_unit_registration(&bytes, service)? == service,
        "systemd 服务登记已变化"
    );
    has_docker_directive(&bytes, service)
}

pub(super) fn discover() -> Result<Option<Service>> {
    let Some(found) = anchor()? else {
        return Ok(None);
    };
    for directory in [
        found.root().to_path_buf(),
        found.root().join("bin"),
        found.management(),
    ] {
        match fs::symlink_metadata(&directory) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => (),
            other => {
                other?;
                verify_dir(&directory)?;
            }
        }
    }
    match fs::symlink_metadata(found.state()) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => (),
        other => {
            let state = other?;
            ensure!(state.is_dir(), "状态目录不能是链接或其他文件类型");
            // 发现只读取受 root 保护的登记；不因系统账号损坏阻止打开恢复菜单。
            // 启动和每个本机 CLI 仍必须分别核对准确的 UID/GID 与 0700 权限。
            let account_state =
                account(false).and_then(|(uid, gid)| verify_state(&found, uid, gid));
            if let Err(error) = account_state {
                eprintln!("安装状态需修复：{error:#}；不会更改既有目录的所有者");
            }
        }
    }
    Ok(unit_registration(Some(&found))?.or(Some(found)))
}

fn properties() -> Result<std::collections::BTreeMap<String, String>> {
    let output = systemctl(&[
        "--no-pager",
        "show",
        "--property=LoadState,FragmentPath,DropInPaths,ActiveState,SubState,MainPID,Result,ExecMainCode,ExecMainStatus,NeedDaemonReload",
        "--",
        NAME,
    ])?;
    Ok(String::from_utf8(output.stdout)?
        .lines()
        .filter_map(|line| line.split_once('='))
        .map(|(key, value)| (key.to_owned(), value.to_owned()))
        .collect())
}

fn owned(service: &Service) -> Result<Option<Status>> {
    let anchor = anchor()?;
    let registration = unit_registration(anchor.as_ref())?;
    let info = properties()?;
    let property = |key: &str| info.get(key).map(String::as_str).unwrap_or("");
    if registration.is_none() {
        ensure!(
            property("LoadState") == "not-found"
                && property("FragmentPath").is_empty()
                && property("DropInPaths").is_empty()
                && property("ActiveState") == "inactive",
            "同名 systemd 服务已在其他位置登记或未完全退出，拒绝接管（{}）",
            property("FragmentPath")
        );
        return Ok(None);
    }
    ensure!(
        registration.as_ref() == Some(service),
        "systemd 服务登记不再匹配本次操作参数"
    );
    ensure!(
        property("LoadState") == "loaded"
            && property("FragmentPath") == UNIT
            && property("DropInPaths").is_empty()
            && property("NeedDaemonReload") == "no",
        "systemd 实际加载位置、drop-in 或磁盘状态不匹配；拒绝操作（LoadState={} FragmentPath={} DropInPaths={} NeedDaemonReload={}）",
        property("LoadState"),
        property("FragmentPath"),
        property("DropInPaths"),
        property("NeedDaemonReload")
    );
    let status = match property("ActiveState") {
        "active" if property("SubState") == "running" => {
            let pid = property("MainPID").parse()?;
            ensure!(pid != 0, "systemd 显示运行，但没有服务主进程");
            Status::Running { pid }
        }
        "activating" | "reloading" => Status::Starting,
        "deactivating" => Status::Stopping,
        "inactive" => Status::Stopped,
        "failed" => Status::Failed(format!(
            "systemd Result={} ExecMainCode={} ExecMainStatus={}；查看服务日志",
            property("Result"),
            property("ExecMainCode"),
            property("ExecMainStatus")
        )),
        other => bail!(
            "systemd 服务报告未识别状态 {other}/{}",
            property("SubState")
        ),
    };
    Ok(Some(status))
}

pub(super) fn status(service: &Service) -> Result<Status> {
    Ok(owned(service)?.unwrap_or(Status::Missing))
}

fn verify_program(service: &Service, executable: &Path) -> Result<(u32, u32)> {
    let (uid, gid) = account(false)?;
    verify_state(service, uid, gid)?;
    ensure!(
        controlled_file(executable)?,
        "没有安装可核对的程序 {}",
        executable.display()
    );
    account_access(uid, gid, "-x", executable)?;
    Ok((uid, gid))
}
fn verify_agent(service: &Service) -> Result<(u32, u32)> {
    verify_program(service, &service.agent())
}

fn wants_link(name: &str) -> Result<bool> {
    let parent = Path::new(WANTS);
    if !parent.try_exists()? {
        return Ok(false);
    }
    verify_dir(parent)?;
    checked_wants_link(&parent.join(name), 0)
}

fn checked_wants_link(path: &Path, owner: u32) -> Result<bool> {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error).context("不能核对同名开机启动链接"),
    };
    ensure!(
        meta.is_symlink()
            && meta.uid() == owner
            && fs::read_link(path)? == Path::new("..").join(path.file_name().unwrap()),
        "同名开机启动项的类型、所有者或目标不符，拒绝接管"
    );
    Ok(true)
}

fn set_wants_link(path: &Path, owner: u32, enabled: bool) -> Result<bool> {
    if checked_wants_link(path, owner)? == enabled {
        return Ok(false);
    }
    if enabled {
        std::os::unix::fs::symlink(Path::new("..").join(path.file_name().unwrap()), path)
            .context("无法登记开机启动链接")?;
    } else {
        fs::remove_file(path).context("无法移除开机启动链接")?;
    }
    fs::File::open(path.parent().unwrap())?.sync_all()?;
    Ok(true)
}

fn remove_wants(name: &str) -> Result<bool> {
    let parent = Path::new(WANTS);
    if !parent.try_exists()? {
        return Ok(false);
    }
    verify_dir(parent)?;
    set_wants_link(&parent.join(name), 0, false)
}

pub(crate) fn autostart(target: crate::plugin_policy::Target, enabled: bool) -> Result<()> {
    use crate::plugin_policy::Target;
    require_admin()?;
    let name = match target {
        Target::Agent => {
            let service = discover()?.context("没有本机 Agent 登记")?;
            if owned(&service)?.is_none() {
                ensure!(!enabled, "未确认 Agent 系统服务归属");
                return remove_dangling_wants(&service);
            }
            NAME
        }
        Target::Panel => {
            panel::verify_boot_unit()?;
            panel::NAME
        }
    };
    if enabled {
        create_dir(Path::new(WANTS), 0o755)?;
        set_wants_link(&Path::new(WANTS).join(name), 0, true)?;
    } else {
        remove_wants(name)?;
    }
    // 重试也重载：上次可能已落盘，但在通知 systemd 前中断。
    systemctl(&["daemon-reload"])?;
    let reply = systemctl(&["show", "--property=UnitFileState", "--value", "--", name])?;
    let actual = String::from_utf8(reply.stdout)?;
    let expected = if enabled { "enabled" } else { "disabled" };
    ensure!(
        wants_link(name)? == enabled && actual.trim() == expected,
        "{name} 开机启动状态应为 {expected}，实际为 {}，请核对其他启动链接后重试",
        actual.trim()
    );
    Ok(())
}

fn remove_dangling_wants(service: &Service) -> Result<()> {
    // 首次安装会在建立锚点前拒绝既有同名开机链接。仅在当前锚点与本次安装一致、
    // 单元文件确实消失且 systemd 也未加载同名服务时，允许收尾这一精确的相对链接。
    ensure!(
        anchor()?.is_some_and(|registered| registered.root() == service.root()),
        "没有匹配的安装锚点，拒绝清理开机链接"
    );
    ensure!(
        owned(service)?.is_none(),
        "仍有同名 systemd 单元，拒绝清理残留链接"
    );
    if remove_wants(NAME)? {
        systemctl(&["daemon-reload"])?;
    }
    Ok(())
}

pub(super) fn register(service: &Service) -> Result<()> {
    require_admin()?;
    verify_agent(service)?;
    ensure!(
        anchor()?.is_some_and(|record| record.root() == service.root()),
        "不存在匹配的系统安装锚点"
    );
    upgrade_agent_unit(service)?;
    runner::ensure_registered(service, runner::Runner::Pty, false)?;
    let registered = anchor()?;
    if let Some(existing) = unit_registration(registered.as_ref())? {
        ensure!(existing == *service, "systemd 服务磁盘登记已变化，拒绝覆盖");
        let info = properties()?;
        ensure!(
            info.get("DropInPaths").is_none_or(String::is_empty)
                && info
                    .get("FragmentPath")
                    .is_none_or(|source| source.is_empty() || source == UNIT),
            "systemd 已加载其他位置的同名服务或额外 drop-in，拒绝接管"
        );
        if info
            .get("LoadState")
            .is_some_and(|state| state == "not-found")
            || info
                .get("NeedDaemonReload")
                .is_some_and(|value| value == "yes")
        {
            systemctl(&["daemon-reload"])?;
        }
        ensure!(owned(service)?.is_some(), "systemd 未加载本安装服务");
    } else {
        remove_dangling_wants(service)?;
        let content = unit(service)?;
        let mut file = tempfile::NamedTempFile::new_in(Path::new(UNIT).parent().unwrap())?;
        use std::io::Write;
        file.write_all(content.as_bytes())?;
        file.as_file()
            .set_permissions(fs::Permissions::from_mode(0o644))?;
        file.as_file().sync_all()?;
        file.persist_noclobber(UNIT)
            .context("无法安装 systemd 单元；同名文件可能已存在")?;
        systemctl(&["daemon-reload"])?;
        ensure!(owned(service)?.is_some(), "systemd 未加载刚登记的服务");
    }
    Ok(())
}

pub(super) fn start(service: &Service) -> Result<()> {
    require_admin()?;
    verify_agent(service)?;
    ensure!(owned(service)?.is_some(), "尚未登记后台服务");
    systemctl(&["start", "--", NAME])?;
    match status(service)? {
        Status::Running { .. } => Ok(()),
        state => bail!("后台服务未进入运行状态：{state:?}"),
    }
}
pub(super) fn stop(service: &Service) -> Result<()> {
    require_admin()?;
    match owned(service)? {
        None | Some(Status::Stopped | Status::Failed(_)) => return Ok(()),
        Some(_) => (),
    }
    systemctl(&["stop", "--", NAME])?;
    ensure!(
        matches!(status(service)?, Status::Stopped | Status::Failed(_)),
        "systemd 未确认后台服务退出"
    );
    Ok(())
}
pub(super) fn unregister(service: &Service) -> Result<()> {
    require_admin()?;
    let agent_owned = owned(service)?.is_some();
    runner::unregister(service, runner::Runner::Pty)?;
    if !agent_owned {
        return if anchor()?.is_some() {
            remove_dangling_wants(service)
        } else {
            Ok(())
        };
    }
    stop(service)?;
    ensure!(owned(service)?.is_some(), "服务登记已被其他操作更改");
    remove_wants(NAME)?;
    ensure!(
        unit_registration(anchor()?.as_ref())?.as_ref() == Some(service),
        "解除开机启动后服务文件已更改，拒绝删除"
    );
    fs::remove_file(UNIT)?;
    fs::File::open(Path::new(UNIT).parent().unwrap())?.sync_all()?;
    // 清理 failed 状态的驻留单元，否则旧记录可能在 daemon-reload 后留在管理器内。
    let _ = systemctl(&["reset-failed", "--", NAME]);
    systemctl(&["daemon-reload"])?;
    ensure!(
        status(service)? == Status::Missing,
        "systemd 中仍有同名服务，未确认后台注销"
    );
    Ok(())
}

pub(super) fn reconfigure(old: &Service, next: &Service) -> Result<()> {
    require_admin()?;
    ensure!(
        matches!(owned(old)?, Some(Status::Stopped | Status::Failed(_))),
        "仅能修改已登记且停止的服务"
    );
    let docker = registered_docker(old)?;
    let previous = fs::read_to_string(UNIT)?;
    replace_unit_content(&gated_agent_unit(
        &render_agent_unit(next, true, docker)?,
        gate_enabled(&previous),
    ))?;
    if let Err(error) = systemctl(&["daemon-reload"]).and_then(|_| owned(next).map(|_| ())) {
        replace_unit_content(&previous)
            .and_then(|_| systemctl(&["daemon-reload"]).map(|_| ()))
            .context("写入新配置失败，且还原原 systemd 配置失败")?;
        return Err(error).context("新 systemd 配置无法加载，已还原原服务配置");
    }
    Ok(())
}
pub(super) fn logs(service: &Service) -> Result<String> {
    ensure!(
        owned(service)?.is_some(),
        "尚未登记后台服务，没有可核对的 systemd 日志"
    );
    let out = checked("journalctl", &["--no-pager", "--lines=40", "--unit", NAME])?;
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

pub(super) fn client_command(service: &Service) -> Result<Command> {
    installed_command(service, &service.root().join("bin/gsm-dev-client"))
}
pub(super) fn owner_command(service: &Service) -> Result<Command> {
    if owned(service)?.is_none() || !registered_docker(service)? {
        return installed_command(service, &service.agent());
    }
    let (uid, gid) = verify_program(service, &service.agent())?;
    let docker_gid =
        runtime::docker_gid()?.context("Agent 已获 Docker 组授权，但相应组已不存在")?;
    // 仅专用的所有者卸载检查和退役操作复用节点已配置的 Docker 附加组。
    // 仍以 _gsm_agent 身份及 NoNewPrivileges 执行，不更改账号、socket 或 systemd 单元。
    let mut command = Command::new(
        tool("setpriv")
            .context("缺少 util-linux 的 setpriv，无法以已授权运行身份检查独立所有者")?,
    );
    command
        .arg("--no-new-privs")
        .arg(format!("--reuid={uid}"))
        .arg(format!("--regid={gid}"))
        .arg(format!("--groups={docker_gid}"))
        .arg("--")
        .arg(service.agent())
        .env_clear()
        .env("PATH", "/usr/sbin:/usr/bin:/sbin:/bin")
        .env("HOME", service.state())
        .current_dir(service.root());
    Ok(command)
}

pub(super) fn installed_command(service: &Service, executable: &Path) -> Result<Command> {
    require_admin()?;
    let (uid, gid) = verify_program(service, executable)?;
    let mut command = Command::new(executable);
    command
        .uid(uid)
        .gid(gid)
        .env_clear()
        .env("PATH", "/usr/sbin:/usr/bin:/sbin:/bin")
        .env("HOME", service.state())
        .current_dir(service.root());
    Ok(command)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn manual_power_changes_only_the_selected_boot_link() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let uid = fs::symlink_metadata(temp.path())?.uid();
        let agent = temp.path().join(NAME);
        let panel = temp.path().join(panel::NAME);
        for path in [&agent, &panel] {
            assert!(set_wants_link(path, uid, true)?);
            assert!(!set_wants_link(path, uid, true)?);
        }
        for (stop, other) in [(&panel, &agent), (&agent, &panel)] {
            assert!(set_wants_link(stop, uid, false)?);
            assert!(!set_wants_link(stop, uid, false)?);
            assert!(!checked_wants_link(stop, uid)?);
            assert!(checked_wants_link(other, uid)?);
            assert!(set_wants_link(stop, uid, true)?);
        }
        Ok(())
    }

    #[test]
    fn validates_dangling_link_identity_without_touching_systemd() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let nominal = temp.path().join("gsm-agent.service");
        let uid = fs::symlink_metadata(temp.path())?.uid();
        assert!(!checked_wants_link(&nominal, uid)?);
        std::os::unix::fs::symlink("../gsm-agent.service", &nominal)?;
        assert!(checked_wants_link(&nominal, uid)?);
        assert!(checked_wants_link(&nominal, uid ^ 1).is_err());
        let panel = temp.path().join("gsm-panel.service");
        std::os::unix::fs::symlink("../gsm-panel.service", &panel)?;
        assert!(checked_wants_link(&panel, uid)?);
        fs::remove_file(&panel)?;
        std::os::unix::fs::symlink("../gsm-agent.service", &panel)?;
        assert!(set_wants_link(&panel, uid, false).is_err());
        assert!(set_wants_link(&panel, uid, true).is_err());
        fs::remove_file(&nominal)?;
        std::os::unix::fs::symlink("../foreign-unit.service", &nominal)?;
        assert!(checked_wants_link(&nominal, uid).is_err());
        assert_eq!(
            fs::read_link(&nominal)?,
            Path::new("../foreign-unit.service")
        );
        Ok(())
    }

    #[test]
    fn validates_rendered_unit_without_registration() -> Result<()> {
        let executable = match tool("systemd-analyze") {
            Ok(path) => path,
            Err(_) => return Ok(()),
        };
        let temp = tempfile::tempdir_in(std::env::current_dir()?)?;
        let root = temp.path().join("with %n $HOME ; 中文 and space");
        let service = Service::new(
            &root,
            "127.0.0.1:36650".parse()?,
            Some("http://node.example:36650"),
            Transport::Plaintext,
        )?;
        fs::create_dir_all(root.join("bin"))?;
        fs::copy(tool("true")?, service.agent())?;
        let path = temp.path().join("gsm-platform-parser-test.service");
        let gated = gated_agent_unit(&unit(&service)?, true);
        assert!(gated.contains(FILE_BUNDLE_CONDITION));
        assert!(!has_docker_directive(&gated, &service)?);
        let docker = gated_agent_unit(&render_agent_unit(&service, true, true)?, true);
        assert!(has_docker_directive(&docker, &service)?);
        assert!(
            has_docker_directive(&format!("{gated}\n[Service]\nUser=root\n"), &service).is_err()
        );
        fs::write(&path, gated)?;
        let out = Command::new(executable)
            .args(["verify", "--man=no"])
            .arg(&path)
            .output()?;
        ensure!(
            out.status.success(),
            "systemd 拒绝生成的服务配置：{}",
            String::from_utf8_lossy(&out.stderr)
        );
        Ok(())
    }
    #[test]
    fn discovers_legacy_unit_byte_for_byte_and_persists_plaintext_in_exec_start() -> Result<()> {
        let legacy = concat!(
            "# GSM setup registration: {\"root\":\"/opt/GSManager\",\"listen\":\"127.0.0.1:4941\",\"advertise\":null}\n",
            "[Unit]\nDescription=GSManager Agent\nAfter=network.target\n\n",
            "[Service]\nType=exec\nUser=_gsm_agent\nGroup=_gsm_agent\nUMask=0077\n",
            "NoNewPrivileges=yes\nCapabilityBoundingSet=\nAmbientCapabilities=\n",
            "ExecStart=\":/opt/GSManager/bin/gsm-agent\" \"--state\" \"/opt/GSManager/state\" \"serve\" \"--listen\" \"127.0.0.1:4941\"\n",
            "KillMode=mixed\nTimeoutStartSec=30s\nTimeoutStopSec=30s\n\n",
            "[Install]\nWantedBy=multi-user.target\n",
        );
        let https = Service::new(
            Path::new("/opt/GSManager"),
            "127.0.0.1:4941".parse()?,
            None,
            Transport::Https,
        )?;
        assert_eq!(parse_unit_registration(legacy, &https)?, https);
        let plain = https.with_network("127.0.0.1:4980".parse()?, None, Transport::Plaintext)?;
        let unit_text = unit(&plain)?;
        assert_eq!(parse_unit_registration(&unit_text, &https)?, plain);
        assert_ne!(plain, https);
        assert!(unit_text.contains("\"transport\":\"plaintext\""));
        assert!(unit_text.contains("\"127.0.0.1:4980\" \"--plaintext\"\n"));
        assert!(
            parse_unit_registration(&unit_text.replace(" \"--plaintext\"", ""), &https).is_err()
        );
        let foreign_anchor = Service::new(
            Path::new("/opt/OtherAgent"),
            https.listen(),
            None,
            Transport::Https,
        )?;
        assert!(parse_unit_registration(&unit_text, &foreign_anchor).is_err());
        let restored = plain.with_network(https.listen(), None, Transport::Https)?;
        assert_eq!(legacy_unit(&restored)?, legacy);
        assert!(unit(&restored)?.contains("Environment=GSM_TERMINAL_ACTIVATION=systemd\n"));
        assert!(unit(&restored)?.contains("KillMode=mixed\n"));
        let with_docker = render_agent_unit(&restored, true, true)?;
        assert!(has_docker_directive(&with_docker, &restored)?);
        assert!(!has_docker_directive(&unit(&restored)?, &restored)?);
        assert_eq!(parse_unit_registration(&with_docker, &https)?, restored);
        assert!(
            parse_unit_registration(&with_docker.replace("Groups=docker", "Groups=root"), &https)
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn escapes_service_argument_as_data() {
        let service = Service::new(
            Path::new("/opt/my Agent %n $HOME ; 'quote\" \\ 中文"),
            "127.0.0.1:3000".parse().unwrap(),
            Some("https://node.example/%n?y=$HOME"),
            Transport::Https,
        )
        .unwrap();
        let text = unit(&service).unwrap();
        assert!(text.contains("ExecStart=\":/opt/my\\x20Agent\\x20%%n\\x20\\x24HOME\\x20\\x3b"));
        assert!(text.contains("%%n\\x3fy\\x3d\\x24HOME"));
        assert_eq!(text.matches("ExecStart=").count(), 1);
        assert!(
            Service::new(
                Path::new("/opt/evil\nExecStart=/bin/sh"),
                "127.0.0.1:3000".parse().unwrap(),
                None,
                Transport::Https,
            )
            .is_err()
        );
    }
}
