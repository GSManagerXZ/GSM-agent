//! 每个安装账户、每个组件一项开机任务。任务以原账户最低权限运行，不依赖离线包目录。
use super::*;
use crate::{install::Installation, panel as managed_panel, plugin_policy::Target, state};
use windows_sys::Win32::System::SystemInformation::GetSystemDirectoryW;

pub(crate) const HELPER: &str = "--setup-boot-task";
pub(crate) const LAUNCH: &str = "--start-at-boot";
const SCRIPT: &str = include_str!("boot.ps1");

fn component(target: Target) -> &'static str {
    match target {
        Target::Agent => state::AGENT,
        Target::Panel => managed_panel::ID,
    }
}

fn directory(target: Target) -> Result<PathBuf> {
    match target {
        Target::Agent => registry(),
        Target::Panel => panel::root(),
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Registration {
    digest: String,
    enabled: bool,
}

fn task_command(target: Target, enabled: bool, write: bool) -> Result<Command> {
    let mut buf = [0u16; 32768];
    let n = unsafe { GetSystemDirectoryW(buf.as_mut_ptr(), buf.len() as u32) } as usize;
    ensure!(n > 0 && n < buf.len(), "无法定位 Windows 系统目录");
    let system = PathBuf::from(OsString::from_wide(&buf[..n]));
    let windows = system.parent().context("系统目录无效")?;
    let path = directory(target)?.join("gsm-boot.exe");
    ensure!(
        path.to_string_lossy().matches('%').count() < 2,
        "计划任务可能展开目录中的环境变量，无法确认开机启动路径"
    );
    let mut command = Command::new(system.join(r"WindowsPowerShell\v1.0\powershell.exe"));
    command
        .creation_flags(CREATE_NO_WINDOW)
        .current_dir(&system)
        .env_clear()
        .env("SystemRoot", windows)
        .env("windir", windows)
        .env("PATH", &system)
        .env("GSM_PATH", path)
        .env("GSM_SID", current_sid()?)
        .env("GSM_COMPONENT", component(target))
        .env("GSM_ARGS", format!("{LAUNCH} {}", component(target)))
        .env("GSM_ENABLE", if enabled { "1" } else { "0" })
        .env("GSM_WRITE", if write { "1" } else { "0" })
        .args(["-NoProfile", "-NonInteractive", "-Command"])
        .stdin(Stdio::null());
    Ok(command)
}

fn task(target: Target, enabled: bool, write: bool) -> Result<u8> {
    let scheduler = "[Activator]::CreateInstance([type]::GetTypeFromProgID('Schedule.Service'))";
    let mut child = task_command(target, enabled, write)?
        .arg(format!("{SCRIPT}\nInvoke-GsmBoot ({scheduler})"))
        .spawn()
        .context("无法启动系统 PowerShell 核对开机任务")?;
    if !wait(child.as_raw_handle(), Duration::from_secs(45))? {
        child.kill()?;
        child.wait()?;
        bail!("等待计划任务服务超时，请核对实际登记后重试");
    }
    let code = child.wait()?.code().context("计划任务操作中断")?;
    u8::try_from(code).context("计划任务操作异常退出")
}

fn reconcile(target: Target, enabled: bool) -> Result<()> {
    let admin = is_admin()?;
    let mut code = u32::from(task(target, enabled, admin)?);
    if !admin && code == 10 {
        let mode = if enabled { "enable" } else { "disable" };
        code = elevated_setup(
            "开机启动",
            &format!("{HELPER} {} {mode} {}", component(target), current_sid()?),
        )?;
    }
    match code {
        11 => Ok(()),
        20 => bail!("同名计划任务的账户、权限、触发器或启动命令不符，未修改，请核对任务计划程序"),
        21 => {
            bail!("计划任务登记或读回失败，请核对任务计划程序、账户批处理登录权限和系统策略后重试")
        }
        _ => bail!("未确认开机任务（返回码 {code}），请用原安装账户确认 UAC 后重试"),
    }
}

// 调用方持有安装锁。先撤销本地意图，再删除任务，已排队的旧任务也不能重新拉起组件。
pub(crate) fn autostart(target: Target, enabled: bool) -> Result<()> {
    let dir = directory(target)?;
    if update_launcher(&dir, enabled, &std::env::current_exe()?)? {
        reconcile(target, enabled)?;
    }
    Ok(())
}

fn update_launcher(dir: &Path, enabled: bool, source: &Path) -> Result<bool> {
    let marker = dir.join("boot.json");
    let launcher = dir.join("gsm-boot.exe");
    let previous = read_record::<Registration>(&marker)?;
    if !enabled {
        if let Some(mut record) = previous {
            record.enabled = false;
            write_record(&marker, &record)?;
            return Ok(true);
        }
        return Ok(false);
    }
    let digest = state::file_digest(source)?;
    let exists = controlled_file(&launcher)?;
    if exists {
        let actual = state::file_digest(&launcher)?;
        ensure!(
            actual == digest || previous.as_ref().is_some_and(|r| r.digest == actual),
            "开机启动程序不属于本安装，未覆盖，请核对后重试"
        );
        if actual != digest {
            state::publish_binary(source, &launcher, &digest, true)?;
        }
    } else {
        state::publish_binary(source, &launcher, &digest, false)?;
    }
    write_record(
        &marker,
        &Registration {
            digest,
            enabled: true,
        },
    )?;
    Ok(true)
}

pub(crate) fn uninstall(target: Target) -> Result<()> {
    autostart(target, false)?;
    let dir = directory(target)?;
    let marker = dir.join("boot.json");
    if let Some(record) = read_record::<Registration>(&marker)? {
        let launcher = dir.join("gsm-boot.exe");
        if controlled_file(&launcher)? {
            state::verify_digest(&launcher, &record.digest)?;
            state::remove_file(&launcher)?;
        }
        state::remove_file(&marker)?;
    }
    Ok(())
}

fn launch(target: Target) -> Result<()> {
    let _lock = installation_lock()?;
    let dir = directory(target)?;
    if !launch_enabled(&dir, &std::env::current_exe()?)? {
        return Ok(());
    }
    match target {
        Target::Agent => {
            let install = Installation::new(discover()?.context("找不到 Agent 安装登记")?);
            install.no_pending()?;
            let record = install.need_record()?;
            install.files.verify_build(state::AGENT, &record.agent)?;
            install.start_locked(&record)?;
        }
        Target::Panel => {
            ensure!(
                !managed_panel::recovery_pending()?,
                "面板有未完成事务，请先恢复"
            );
            managed_panel::start_build(&managed_panel::record()?.context("找不到面板安装登记")?)?;
        }
    }
    Ok(())
}

fn launch_enabled(dir: &Path, executable: &Path) -> Result<bool> {
    let Some(record) = read_record::<Registration>(&dir.join("boot.json"))? else {
        return Ok(false);
    };
    if !record.enabled {
        return Ok(false);
    }
    let launcher = dir.join("gsm-boot.exe");
    ensure!(
        controlled_file(&launcher)? && executable.canonicalize()? == launcher.canonicalize()?,
        "开机启动程序路径不匹配"
    );
    state::verify_digest(&launcher, &record.digest)?;
    Ok(true)
}

pub(crate) fn run(mode: &str, args: Vec<OsString>) -> Result<u8> {
    let target = match args.first().and_then(|s| s.to_str()) {
        Some(state::AGENT) => Target::Agent,
        Some(managed_panel::ID) => Target::Panel,
        _ => bail!("开机任务组件无效"),
    };
    match (mode, args.as_slice()) {
        (LAUNCH, [_]) => {
            launch(target)?;
            Ok(0)
        }
        (HELPER, [_, action, sid]) if action == "enable" || action == "disable" => {
            ensure!(
                is_admin()? && sid == OsStr::new(&current_sid()?),
                "请使用安装账户确认管理员权限，不能代其他账户登记任务"
            );
            task(target, action == "enable", true)
        }
        _ => bail!("开机任务参数无效"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn queued_boot_rechecks_manual_stop_under_lock_and_keeps_other_component() -> Result<()> {
        let temp = tempfile::tempdir_in(local_app_data()?)?;
        let source = temp.path().join("setup.exe");
        fs::write(&source, b"setup")?;
        let agent = temp.path().join("agent");
        let panel = temp.path().join("panel");
        for dir in [&agent, &panel] {
            create_dir(dir)?;
            assert!(!update_launcher(dir, false, &source)?);
            assert!(update_launcher(dir, true, &source)?);
        }
        let key = format!("boot-test-{}", std::process::id());
        let lock = named_lock(&key)?;
        let (send, recv) = std::sync::mpsc::channel();
        let queued = panel.clone();
        let worker = std::thread::spawn(move || -> Result<bool> {
            send.send(())?;
            let _lock = named_lock(&key)?;
            launch_enabled(&queued, &queued.join("gsm-boot.exe"))
        });
        recv.recv()?;
        assert!(update_launcher(&panel, false, &source)?);
        drop(lock);
        assert!(!worker.join().unwrap()?);
        assert!(launch_enabled(&agent, &agent.join("gsm-boot.exe"))?);
        assert!(update_launcher(&panel, true, &source)?);
        let exe = panel.join("gsm-boot.exe");
        assert!(launch_enabled(&panel, &exe)?);
        assert!(launch_enabled(&panel, &source).is_err());
        fs::write(&exe, b"foreign")?;
        assert!(launch_enabled(&panel, &exe).is_err());
        assert!(update_launcher(&panel, true, &source).is_err());
        assert_eq!(fs::read(exe)?, b"foreign");
        Ok(())
    }

    #[test]
    fn scheduler_fixture_checks_start_stop_and_foreign_task_without_registering() -> Result<()> {
        let fixture = include_str!("boot_tests.ps1");
        for (target, enabled, scenario, expected) in [
            (Target::Panel, true, "new", 11),
            (Target::Agent, true, "existing", 11),
            (Target::Agent, false, "existing", 11),
            (Target::Panel, false, "foreign", 20),
            (Target::Agent, true, "foreign", 20),
        ] {
            let output = task_command(target, enabled, true)?
                .env("GSM_CASE", scenario)
                .arg(format!("{SCRIPT}\n{fixture}"))
                .output()?;
            assert_eq!(
                output.status.code(),
                Some(expected),
                "{scenario}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        Ok(())
    }
}
