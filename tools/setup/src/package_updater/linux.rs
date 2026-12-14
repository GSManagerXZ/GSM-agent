use super::*;
use gsm_release_package::maintenance::UPDATER_COMMAND;
use std::{
    ffi::CString,
    os::{
        fd::{AsRawFd, FromRawFd},
        unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt},
    },
    process::{Command, Stdio},
};

const SERVICE: &str = "gsm-package-updater.service";
const WATCH: &str = "gsm-package-updater.path";
const TIMER: &str = "gsm-package-updater.timer";
const UNIT_ROOT: &str = "/etc/systemd/system";

pub(super) fn verify_management(service: &Service) -> Result<()> {
    ensure!(
        platform::is_admin()?,
        "Linux 安装更新执行器需要本机管理员权限"
    );
    controlled_directory(&service.management())
}

fn controlled_directory(path: &Path) -> Result<()> {
    for parent in path.ancestors() {
        let meta = fs::symlink_metadata(parent)?;
        ensure!(
            meta.is_dir() && meta.uid() == 0 && meta.mode() & 0o022 == 0,
            "更新执行器目录须归 root 所有且不可被其他账号写入"
        );
    }
    Ok(())
}

fn trusted_file(path: &Path) -> Result<Option<fs::Metadata>> {
    controlled_directory(path.parent().context("本机受保护文件没有父目录")?)?;
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    ensure!(
        meta.is_file() && meta.uid() == 0 && meta.mode() & 0o022 == 0 && meta.nlink() == 1,
        "更新执行器管理文件须为 root 保护的单一常规文件"
    );
    Ok(Some(meta))
}

pub(super) fn verify_binary(_service: &Service, path: &Path) -> Result<bool> {
    let Some(meta) = trusted_file(path)? else {
        return Ok(false);
    };
    ensure!(meta.mode() & 0o111 == 0o111, "更新执行器不可执行");
    Ok(true)
}

pub(super) fn verify_results(service: &Service) -> Result<bool> {
    if !state::directory(&results(service))? {
        return Ok(false);
    }
    controlled_directory(&results(service))?;
    Ok(true)
}

pub(super) fn ensure_results(service: &Service) -> Result<()> {
    let path = results(service);
    if !verify_results(service)? {
        fs::DirBuilder::new().mode(0o755).create(&path)?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755))?;
        sync(&service.management())?;
    }
    ensure!(
        fs::symlink_metadata(&path)?.mode() & 0o777 == 0o755,
        "更新回执目录须允许节点读取但不可写入"
    );
    Ok(())
}

pub(super) fn open_input(service: &Service, directory: &str, name: &str) -> Result<Option<File>> {
    let owner = platform::updater_state_owner(service)?;
    let root = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(service.root())?;
    open_private_from(&root, owner, directory, name)
}

fn open_child(dir: &File, name: &str, flags: i32) -> io::Result<Option<File>> {
    if name.is_empty() || name == "." || name == ".." || name.contains('/') {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "不是单一路径段",
        ));
    }
    let name = CString::new(name)?;
    // 目录 FD 固定，永不跟随 Agent 可替换的链接或穿越请求指定目录。
    let raw = unsafe {
        libc::openat(
            dir.as_raw_fd(),
            name.as_ptr(),
            flags | libc::O_CLOEXEC | libc::O_NOFOLLOW,
        )
    };
    if raw < 0 {
        let error = io::Error::last_os_error();
        if error.kind() == io::ErrorKind::NotFound {
            return Ok(None);
        }
        return Err(error);
    }
    // openat 成功后唯一拥有该 FD。
    Ok(Some(unsafe { File::from_raw_fd(raw) }))
}

fn verify_private(meta: &fs::Metadata, owner: (u32, u32), dev: u64, directory: bool) -> Result<()> {
    ensure!(
        meta.uid() == owner.0 && meta.gid() == owner.1 && meta.dev() == dev,
        "更新交接不属于已核验的节点状态目录"
    );
    ensure!(
        if directory {
            meta.is_dir() && meta.mode() & 0o777 == 0o700
        } else {
            meta.is_file() && meta.nlink() == 1 && meta.mode() & 0o777 == 0o600
        },
        "更新交接要求私有目录和可核验的单链接普通文件"
    );
    Ok(())
}

fn open_private_from(
    root: &File,
    owner: (u32, u32),
    directory: &str,
    name: &str,
) -> Result<Option<File>> {
    let Some(state) = open_child(root, "state", libc::O_DIRECTORY | libc::O_RDONLY)? else {
        return Ok(None);
    };
    let state_meta = state.metadata()?;
    verify_private(&state_meta, owner, state_meta.dev(), true)?;
    let Some(parent) = open_child(&state, directory, libc::O_DIRECTORY | libc::O_RDONLY)? else {
        return Ok(None);
    };
    verify_private(&parent.metadata()?, owner, state_meta.dev(), true)?;
    let Some(pin) = open_child(&parent, name, libc::O_PATH)? else {
        return Ok(None);
    };
    let stat = pin.metadata()?;
    verify_private(&stat, owner, state_meta.dev(), false)?;
    // O_PATH 让设备、FIFO 或链接不会在验证类型前被作为可读文件打开；重新打开的是同一 inode。
    let path = format!("/proc/self/fd/{}", pin.as_raw_fd());
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(path)?;
    let read = file.metadata()?;
    verify_private(&read, owner, state_meta.dev(), false)?;
    ensure!(read.ino() == stat.ino(), "更新交接文件在读取时发生变化");
    Ok(Some(file))
}

fn unit_contents(service: &Service) -> Result<[(&'static str, String); 3]> {
    let path = binary(service);
    let executable = path.to_str().context("执行器路径须是 UTF-8")?;
    let mut command = String::from("\":");
    for ch in executable.chars() {
        match ch {
            '%' => command.push_str("%%"),
            '"' => command.push_str("\\\""),
            '\\' => command.push_str("\\\\"),
            ' ' => command.push_str("\\x20"),
            _ => command.push(ch),
        }
    }
    command.push('"');
    let watched = service.state().join(REQUEST_DIRECTORY);
    let watched = watched
        .to_str()
        .context("交接目录须是 UTF-8")?
        .replace('%', "%%");
    let owner = format!(
        "# GSM package updater: {}\n",
        serde_json::to_string(service.root())?
    );
    Ok([
        (
            SERVICE,
            format!(
                "{owner}[Unit]\nDescription=GSManager package updater\nAfter=local-fs.target\n\n[Service]\nType=oneshot\nUser=root\nUMask=0077\nNoNewPrivileges=yes\nExecStart={command} {UPDATER_COMMAND}\nTimeoutStartSec=10min\n"
            ),
        ),
        (
            WATCH,
            format!(
                "{owner}[Unit]\nDescription=GSManager package update handoff\n\n[Path]\nPathChanged={watched}\nUnit={SERVICE}\n\n[Install]\nWantedBy=multi-user.target\n"
            ),
        ),
        (
            TIMER,
            format!(
                "{owner}[Unit]\nDescription=GSManager package updater recovery\n\n[Timer]\nOnBootSec=45s\nOnUnitInactiveSec=60s\nAccuracySec=5s\nUnit={SERVICE}\n\n[Install]\nWantedBy=timers.target\n"
            ),
        ),
    ])
}

fn ctl(args: &[&str]) -> Result<String> {
    let command = ["/usr/bin/systemctl", "/bin/systemctl"]
        .into_iter()
        .find(|p| Path::new(p).is_file())
        .context("未找到 systemctl")?;
    let output = Command::new(command)
        .env_clear()
        .env("LC_ALL", "C")
        .env("PATH", "/usr/sbin:/usr/bin:/sbin:/bin")
        .args(args)
        .stdin(Stdio::null())
        .output()?;
    ensure!(
        output.status.success(),
        "systemd 更新执行器管理失败：{}",
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(String::from_utf8(output.stdout)?)
}

fn check_unit(name: &str, content: &str) -> Result<bool> {
    let path = Path::new(UNIT_ROOT).join(name);
    if trusted_file(&path)?.is_none() {
        return Ok(false);
    }
    ensure!(
        fs::read_to_string(&path)? == content,
        "拒绝接管内容不同的 systemd 更新执行器单元 {name}"
    );
    Ok(true)
}

fn verify_loaded_unit(name: &str, present: bool) -> Result<()> {
    let output = ctl(&[
        "show",
        "--all",
        "--property=LoadState,FragmentPath,DropInPaths,NeedDaemonReload",
        "--",
        name,
    ])?;
    let fields: std::collections::BTreeMap<_, _> = output
        .lines()
        .filter_map(|line| line.split_once('='))
        .collect();
    let fragment = format!("{UNIT_ROOT}/{name}");
    let safe = if present {
        fields.get("LoadState") == Some(&"loaded")
            && fields.get("FragmentPath") == Some(&fragment.as_str())
            && fields.get("NeedDaemonReload") == Some(&"no")
    } else {
        fields.get("LoadState") == Some(&"not-found") && fields.get("FragmentPath") == Some(&"")
    };
    ensure!(
        safe && fields.get("DropInPaths") == Some(&""),
        "已加载的更新执行器单元与本机安装不符：{name}"
    );
    Ok(())
}

pub(super) fn check_registration(service: &Service) -> Result<()> {
    controlled_directory(Path::new(UNIT_ROOT))?;
    for (name, content) in unit_contents(service)? {
        if !check_unit(name, &content)? {
            verify_loaded_unit(name, false)?;
        }
    }
    Ok(())
}

pub(super) fn verify_registration(service: &Service) -> Result<()> {
    for (name, content) in unit_contents(service)? {
        ensure!(check_unit(name, &content)?, "缺少已部署的更新器单元 {name}");
        verify_loaded_unit(name, true)?;
    }
    for name in [WATCH, TIMER] {
        ctl(&["is-active", "--", name])?;
    }
    Ok(())
}

pub(super) fn quiesce(service: &Service) -> Result<()> {
    for (name, content) in unit_contents(service)?.into_iter().skip(1) {
        if check_unit(name, &content)? {
            verify_loaded_unit(name, true)?;
            ctl(&["stop", "--", name])?;
        }
    }
    let [(name, content), ..] = unit_contents(service)?;
    if check_unit(name, &content)? {
        verify_loaded_unit(name, true)?;
        // 安装锁保证旧执行器若仍存活，只可能在等待新事务，不能正在切换载荷。
        ctl(&["stop", "--", name])?;
    }
    Ok(())
}

pub(super) fn register(service: &Service) -> Result<()> {
    let root = Path::new(UNIT_ROOT);
    check_registration(service)?;
    let units = unit_contents(service)?;
    for (name, content) in &units {
        let exists = check_unit(name, content)?;
        if exists {
            continue;
        }
        let mut file = tempfile::NamedTempFile::new_in(root)?;
        file.write_all(content.as_bytes())?;
        file.as_file()
            .set_permissions(fs::Permissions::from_mode(0o644))?;
        file.as_file().sync_all()?;
        file.persist_noclobber(root.join(name))?;
    }
    sync(root)?;
    ctl(&["daemon-reload"])?;
    for (name, _) in &units {
        verify_loaded_unit(name, true)?;
    }
    ctl(&["enable", "--now", "--", WATCH, TIMER])?;
    for name in [WATCH, TIMER] {
        ctl(&["is-enabled", "--", name])?;
        ctl(&["is-active", "--", name])?;
    }
    Ok(())
}

pub(super) fn unregister(service: &Service) -> Result<()> {
    let root = Path::new(UNIT_ROOT);
    let units = unit_contents(service)?;
    let existing: Vec<_> = units
        .iter()
        .map(|(name, content)| check_unit(name, content))
        .collect::<Result<_>>()?;
    if existing.iter().any(|present| *present) {
        ctl(&["daemon-reload"])?;
        for ((name, _), present) in units.iter().zip(&existing) {
            if *present {
                verify_loaded_unit(name, true)?;
            }
        }
    }
    for ((name, _), present) in units.iter().zip(&existing).skip(1) {
        if *present {
            ctl(&["disable", "--now", "--", name])?;
        }
    }
    for ((name, _), present) in units.iter().zip(&existing) {
        if *present {
            fs::remove_file(root.join(name))?;
        }
    }
    if existing.into_iter().any(|present| present) {
        sync(root)?;
        ctl(&["daemon-reload"])?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn private_open_pins_regular_files_and_rejects_links_and_pipes() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let state = root.join("state");
        let input = state.join("package-update");
        for dir in [&state, &input] {
            fs::DirBuilder::new().mode(0o700).create(dir)?;
        }
        let name = "request.json";
        let path = input.join(name);
        fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)?
            .write_all(b"safe")?;
        let meta = fs::metadata(&state)?;
        let uid = (meta.uid(), meta.gid());
        let root = File::open(root)?;
        let mut file = open_private_from(&root, uid, "package-update", name)?.unwrap();
        let alias = input.join("alias");
        fs::hard_link(&path, &alias)?;
        assert!(open_private_from(&root, uid, "package-update", name).is_err());
        fs::remove_file(alias)?;
        fs::remove_file(&path)?;
        symlink("/etc/passwd", &path)?;
        assert!(open_private_from(&root, uid, "package-update", name).is_err());
        fs::remove_file(&path)?;
        let mode = CString::new(path.as_os_str().as_encoded_bytes())?;
        assert_eq!(unsafe { libc::mkfifo(mode.as_ptr(), 0o600) }, 0);
        assert!(open_private_from(&root, uid, "package-update", name).is_err());
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)?;
        assert_eq!(bytes, b"safe");
        Ok(())
    }

    #[test]
    fn unit_targets_fixed_executable_with_escaped_root_and_uses_recovery_timer() -> Result<()> {
        let service = Service::new(
            Path::new("/opt/Agent %n $HOME"),
            "127.0.0.1:1234".parse()?,
            None,
            crate::transport::Transport::Https,
        )?;
        let [(_, exec), (_, watch), (_, timer)] = unit_contents(&service)?;
        assert!(exec.contains(r#"ExecStart=":/opt/Agent\x20%%n\x20$HOME/.gsm-setup/gsm-package-updater" --agent-package-update"#));
        assert!(watch.contains("PathChanged=/opt/Agent %%n $HOME/state/package-update"));
        assert!(!watch.contains("PathExists="));
        assert!(timer.contains("OnBootSec="));
        Ok(())
    }
}
