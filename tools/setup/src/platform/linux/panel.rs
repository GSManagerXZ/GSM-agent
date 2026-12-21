use super::*;
use crate::{
    panel::{ID, SETTINGS, clear_data},
    state,
};
use std::collections::BTreeMap;

#[path = "panel/updater.rs"]
mod updater;
pub(crate) use updater::*;

const ROOT: &str = "/opt/GSManager-panel";
const UNIT: &str = "/etc/systemd/system/gsm-panel.service";
pub(super) const NAME: &str = "gsm-panel.service";
const INSTALL: &str = "\n[Install]\nWantedBy=multi-user.target\n";
const USER: &str = "_gsm_panel";
const HOME: &str = "/nonexistent/gsm-panel";

pub fn root() -> Result<PathBuf> {
    Ok(PathBuf::from(ROOT))
}
fn binary() -> PathBuf {
    Path::new(ROOT).join(ID)
}
fn marker() -> PathBuf {
    Path::new(ROOT).join("panel-owned.json")
}
fn data() -> PathBuf {
    Path::new(ROOT).join("data")
}

pub fn owned() -> Result<bool> {
    if !state::directory(Path::new(ROOT))? {
        return Ok(false);
    }
    verify_dir(Path::new(ROOT))?;
    if !controlled_file(&marker())? {
        return Ok(false);
    }
    ensure!(
        state::read::<u32>(&marker())? == Some(1),
        "无法识别面板安装归属记录"
    );
    Ok(true)
}

fn verify_data(uid: u32, gid: u32) -> Result<()> {
    let md = fs::symlink_metadata(data()).context("面板数据目录不存在")?;
    ensure!(
        md.is_dir() && md.uid() == uid && md.gid() == gid && md.mode() & 0o077 == 0,
        "面板数据目录应由专用账号独占，不接管其他目录"
    );
    Ok(())
}

pub fn prepare() -> Result<()> {
    require_admin()?;
    properties(true)?;
    if !owned()? {
        ensure!(
            !state::directory(Path::new(ROOT))?
                || fs::read_dir(ROOT)?.next().transpose()?.is_none(),
            "面板安装目录包含未登记文件，不会覆盖"
        );
        create_dir(Path::new(ROOT), 0o755)?;
        state::write(&marker(), &1u32)?;
    }
    let existing = state::directory(&data())?;
    let (uid, gid) = system_account(USER, HOME, !existing)?;
    if !existing {
        fs::DirBuilder::new().mode(0o700).create(data())?;
        std::os::unix::fs::chown(data(), Some(uid), Some(gid))?;
    }
    verify_data(uid, gid)
}

pub fn prepare_probe(command: &mut Command, temp: &Path) -> Result<()> {
    require_admin()?;
    // 首装时尚无专用账号，临时静态检查也不能以 root 运行候选程序。
    let (uid, gid) = if fs::read_to_string("/etc/passwd")?
        .lines()
        .any(|line| line.split(':').next() == Some(USER))
    {
        system_account(USER, HOME, false)?
    } else {
        let nobody = checked("getent", &["passwd", "nobody"])?;
        let entry = String::from_utf8(nobody.stdout)?;
        let mut fields = entry.split(':').skip(2);
        (
            fields.next().context("缺少临时低权限 UID")?.parse()?,
            fields.next().context("缺少临时低权限 GID")?.parse()?,
        )
    };
    ensure!(uid != 0 && gid != 0, "临时面板预检须使用非 root 身份");
    fs::set_permissions(temp, fs::Permissions::from_mode(0o711))?;
    command.env_clear().uid(uid).gid(gid);
    Ok(())
}

pub fn command(executable: &Path) -> Result<Command> {
    ensure!(
        owned()? && executable.parent() == Some(Path::new(ROOT)) && controlled_file(executable)?,
        "面板程序不属于受保护的安装目录"
    );
    let (uid, gid) = system_account(USER, HOME, false)?;
    verify_data(uid, gid)?;
    let mut command = Command::new(executable);
    command
        .uid(uid)
        .gid(gid)
        .current_dir(ROOT)
        .env_clear()
        .env("GSM_PANEL_DATA_DIR", data())
        .env("GSM_PANEL_SETTINGS", Path::new(ROOT).join(SETTINGS))
        .env(crate::plugin_policy::PANEL_ENV, policy_path());
    Ok(command)
}

fn unit() -> String {
    format!(
        "# GSManager Panel setup registration\n[Unit]\nDescription=GSManager Panel\nAfter=network.target\n\n[Service]\nType=exec\nUser={USER}\nGroup={USER}\nNoNewPrivileges=yes\nUMask=0077\nWorkingDirectory={ROOT}\nEnvironment={}\nEnvironment={}\nEnvironment={}\nEnvironment={}\nExecStart=:{}\nTimeoutStopSec=30s\n{INSTALL}",
        quote_systemd(std::ffi::OsStr::new(&format!(
            "GSM_PANEL_DATA_DIR={}",
            data().display()
        ))),
        quote_systemd(std::ffi::OsStr::new(&format!(
            "GSM_PANEL_SETTINGS={ROOT}/{SETTINGS}"
        ))),
        updater_environment(),
        policy_environment(),
        quote_systemd(binary().as_os_str())
    )
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Registration {
    Absent,
    Legacy,
    Previous,
    WithoutSigningPolicy,
    WithoutInstall,
    Current,
}

fn registration() -> Result<Registration> {
    if !controlled_file(Path::new(UNIT))? {
        return Ok(Registration::Absent);
    }
    ensure!(owned()?, "同名 systemd 服务不属于本安装，拒绝接管或覆盖");
    registration_content(&fs::read_to_string(UNIT)?)
}

fn updater_environment() -> String {
    quote_systemd(std::ffi::OsStr::new(&format!(
        "{}={ROOT}/updater",
        crate::panel_updater::ENV
    )))
}

fn policy_path() -> PathBuf {
    Path::new(ROOT).join(gsm_release_package::policy::linux::LOCK_FILE)
}

fn policy_environment() -> String {
    quote_systemd(std::ffi::OsStr::new(&format!(
        "{}={}",
        crate::plugin_policy::PANEL_ENV,
        policy_path().display()
    )))
}

fn without_signing_unit(current: &str) -> String {
    current.replace(&format!("Environment={}\n", policy_environment()), "")
}

fn previous_unit(current: &str) -> String {
    without_signing_unit(current).replace(&format!("Environment={}\n", updater_environment()), "")
}

pub(crate) fn policy_environment_ready(pid: u32) -> Result<bool> {
    let expected = format!(
        "{}={}",
        crate::plugin_policy::PANEL_ENV,
        policy_path().display()
    );
    let actual =
        fs::read(format!("/proc/{pid}/environ")).context("无法核对正在运行面板的签名策略环境")?;
    Ok(actual
        .split(|byte| *byte == 0)
        .any(|item| item == expected.as_bytes()))
}

fn legacy_unit(previous: &str) -> String {
    previous.replace(
        &format!("WorkingDirectory={ROOT}\n"),
        &format!("WorkingDirectory=\"{ROOT}\"\n"),
    )
}

fn registration_content(content: &str) -> Result<Registration> {
    let current = unit();
    if content == current {
        return Ok(Registration::Current);
    }
    let current = current.strip_suffix(INSTALL).unwrap();
    if content == current {
        return Ok(Registration::WithoutInstall);
    }
    if content == without_signing_unit(current) {
        return Ok(Registration::WithoutSigningPolicy);
    }
    let old = previous_unit(current);
    if content == old {
        return Ok(Registration::Previous);
    }
    if content == legacy_unit(&old) {
        return Ok(Registration::Legacy);
    }
    bail!("面板 systemd 单元与本安装登记不符，拒绝接管或覆盖")
}

fn query() -> Result<BTreeMap<String, String>> {
    let info = systemctl(&[
        "--no-pager",
        "show",
        "--property=LoadState,FragmentPath,DropInPaths,ActiveState,MainPID,NeedDaemonReload",
        "--",
        NAME,
    ])?;
    Ok(String::from_utf8(info.stdout)?
        .lines()
        .filter_map(|line| line.split_once('='))
        .map(|(key, value)| (key.to_owned(), value.to_owned()))
        .collect())
}

fn needs_reload(disk: Registration, values: &BTreeMap<String, String>) -> Result<bool> {
    let property = |key: &str| values.get(key).map(String::as_str).unwrap_or("");
    let drop_ins = property("DropInPaths");
    ensure!(
        drop_ins.is_empty(),
        "面板 systemd 服务有自定义覆盖（{drop_ins}）；未接管或修改该服务"
    );
    let load = property("LoadState");
    let fragment = property("FragmentPath");
    let active = property("ActiveState");
    let pid = property("MainPID");
    let reload = property("NeedDaemonReload");
    let stopped = matches!(active, "inactive" | "failed") && pid == "0";
    match (disk, load, fragment, reload) {
        (disk, "loaded", UNIT, "no" | "yes") if disk != Registration::Absent => {
            Ok(disk == Registration::Legacy || reload == "yes")
        }
        // 旧单元导致 bad-setting；写入修正版后中断也会留下相同缓存。
        (disk, "bad-setting", UNIT, _) if disk != Registration::Absent && stopped => Ok(true),
        (disk, "not-found", "", _) if active == "inactive" && pid == "0" => {
            Ok(disk != Registration::Absent)
        }
        _ => bail!(
            "面板 systemd 加载来源或状态与登记不符，不会接管（LoadState={load}, FragmentPath={fragment}, ActiveState={active}, MainPID={pid}, NeedDaemonReload={reload}）"
        ),
    }
}

fn properties(allow_reload: bool) -> Result<BTreeMap<String, String>> {
    let on_disk = registration()?;
    let mut values = query()?;
    let migration = !matches!(on_disk, Registration::Absent | Registration::Current);
    if needs_reload(on_disk, &values)? || (allow_reload && migration) {
        ensure!(
            allow_reload,
            "面板 systemd 已核对自有单元但尚未同步；请使用菜单「更新运行环境」或恢复未完成事务"
        );
        if migration {
            publish_unit(true)?;
        }
        systemctl(&["daemon-reload"]).context("重新加载面板 systemd 登记失败")?;
        values = query()?;
        ensure!(
            registration()? == Registration::Current
                && !needs_reload(Registration::Current, &values)?,
            "重载后 systemd 仍未同步自有面板单元；请检查 systemd 日志后重试"
        );
    }
    Ok(values)
}

fn publish_unit(replace_legacy: bool) -> Result<()> {
    use std::io::Write;
    let parent = Path::new(UNIT).parent().unwrap();
    let mut file = tempfile::NamedTempFile::new_in(parent)?;
    file.write_all(unit().as_bytes())?;
    file.as_file()
        .set_permissions(fs::Permissions::from_mode(0o644))?;
    file.as_file().sync_all()?;
    if replace_legacy {
        ensure!(
            !matches!(
                registration()?,
                Registration::Absent | Registration::Current
            ),
            "面板旧单元已变化，未覆盖；请重新核对"
        );
        file.persist(UNIT).context("无法迁移面板 systemd 服务")?;
    } else {
        file.persist_noclobber(UNIT)
            .context("无法登记面板 systemd 服务")?;
    }
    fs::File::open(parent)?.sync_all()?;
    Ok(())
}

pub fn register() -> Result<()> {
    if registration()? == Registration::Absent {
        properties(false)?;
        ensure!(
            !wants_link(NAME)?,
            "已有同名面板开机链接，未接管，请核对后重试"
        );
        ensure!(
            owned()? && controlled_file(&binary())?,
            "未找到已核对归属的面板程序"
        );
        publish_unit(false)?;
        systemctl(&["daemon-reload"])?;
    }
    properties(true)?;
    Ok(())
}

pub(super) fn verify_boot_unit() -> Result<()> {
    properties(true)?;
    ensure!(
        registration()? == Registration::Current,
        "未确认面板系统服务归属"
    );
    Ok(())
}

pub fn preview_pid() -> Result<Option<u32>> {
    // 可修复的旧登记只做归属校验；迁移与 daemon-reload 仍在确认后执行。
    let info = query()?;
    needs_reload(registration()?, &info)?;
    read_pid(info)
}

pub fn pid() -> Result<Option<u32>> {
    read_pid(properties(false)?)
}

fn read_pid(info: BTreeMap<String, String>) -> Result<Option<u32>> {
    let Some(pid) = info
        .get("MainPID")
        .and_then(|pid| pid.parse::<u32>().ok())
        .filter(|pid| *pid != 0)
    else {
        ensure!(
            info.get("ActiveState")
                .is_some_and(|v| matches!(v.as_str(), "failed" | "inactive")),
            "面板处于 systemd 启停途中，请稍后重试"
        );
        return Ok(None);
    };
    Ok(Some(pid))
}

pub fn start() -> Result<()> {
    register()?;
    systemctl(&["start", "--", NAME])?;
    Ok(())
}

pub fn stop() -> Result<()> {
    let info = properties(true)?;
    if info.get("LoadState").is_some_and(|state| state == "loaded") {
        systemctl(&["stop", "--", NAME])?;
        ensure!(pid()?.is_none(), "面板系统服务还未停止");
    }
    Ok(())
}

pub fn unregister() -> Result<()> {
    stop()?;
    if registration()? == Registration::Current {
        remove_wants(NAME)?;
        state::remove_file(Path::new(UNIT))?;
        systemctl(&["daemon-reload"])?;
    }
    Ok(())
}

pub fn remove_data() -> Result<()> {
    if state::directory(&data())? {
        let (uid, gid) = system_account(USER, HOME, false)?;
        verify_data(uid, gid)?;
        clear_data(&data())?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn info(load: &str, fragment: &str, reload: &str) -> BTreeMap<String, String> {
        [
            ("LoadState", load),
            ("FragmentPath", fragment),
            ("NeedDaemonReload", reload),
            ("DropInPaths", ""),
            ("ActiveState", "inactive"),
            ("MainPID", "0"),
        ]
        .into_iter()
        .map(|(key, value)| (key.into(), value.into()))
        .collect()
    }

    #[test]
    fn only_recognizes_exact_legacy_unit() -> Result<()> {
        let current = unit();
        assert!(
            current
                .lines()
                .any(|line| line == format!("WorkingDirectory={ROOT}"))
        );
        assert_eq!(registration_content(&current)?, Registration::Current);
        let old = current.strip_suffix(INSTALL).unwrap();
        assert_eq!(registration_content(old)?, Registration::WithoutInstall);
        assert_eq!(
            registration_content(&without_signing_unit(old))?,
            Registration::WithoutSigningPolicy
        );
        assert!(
            registration_content(&current.replace("multi-user.target", "graphical.target"))
                .is_err()
        );
        let previous = previous_unit(old);
        assert_eq!(registration_content(&previous)?, Registration::Previous);
        let legacy = legacy_unit(&previous);
        assert_eq!(registration_content(&legacy)?, Registration::Legacy);
        assert!(registration_content(&legacy.replace("UMask=0077", "UMask=0022")).is_err());
        Ok(())
    }

    #[test]
    fn reloads_only_recognized_registrations() -> Result<()> {
        use Registration::*;
        let invalid_old_cache = info("bad-setting", UNIT, "no");
        assert!(needs_reload(Legacy, &invalid_old_cache)?);
        assert!(needs_reload(Current, &invalid_old_cache)?);
        assert!(needs_reload(Absent, &invalid_old_cache).is_err());
        let not_loaded = info("not-found", "", "no");
        assert!(needs_reload(Current, &not_loaded)?);
        assert!(!needs_reload(Absent, &not_loaded)?);
        assert!(needs_reload(Current, &info("loaded", UNIT, "yes"))?);
        assert!(!needs_reload(Current, &info("loaded", UNIT, "no"))?);
        assert!(!needs_reload(Previous, &info("loaded", UNIT, "no"))?);
        assert!(
            needs_reload(
                Legacy,
                &info("loaded", "/run/systemd/transient/gsm-panel.service", "yes")
            )
            .is_err()
        );
        let mut overridden = invalid_old_cache;
        overridden.insert(
            "DropInPaths".into(),
            "/etc/systemd/system/gsm-panel.service.d/manual.conf".into(),
        );
        assert!(needs_reload(Legacy, &overridden).is_err());
        Ok(())
    }
}
