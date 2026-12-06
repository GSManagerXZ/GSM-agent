use super::*;

const SERVICE_NAME: &str = "gsm-agent-pty-runner.service";
const PATH_NAME: &str = "gsm-agent-pty-runner.path";
const WANTS_PATH: &str = "/etc/systemd/system/multi-user.target.wants/gsm-agent-pty-runner.path";
const WANT_TARGET: &str = "../gsm-agent-pty-runner.path";

#[derive(Serialize)]
struct RunnerRegistration<'a> {
    root: &'a Path,
}

fn marker(service: &Service) -> Result<String> {
    Ok(format!(
        "{MARKER}{}",
        serde_json::to_string(&RunnerRegistration {
            root: service.root(),
        })?
    ))
}

fn systemd_path(path: &Path) -> Result<String> {
    let value = path.to_str().context("systemd 路径须为有效 Unicode")?;
    ensure!(path.is_absolute(), "systemd 路径必须是绝对路径");
    Ok(value.replace('%', "%%"))
}

fn runner_service(service: &Service) -> Result<String> {
    let activate = service.state().join("terminal-pty/activate");
    let state = service.state();
    let executable = std::ffi::OsString::from(format!(":{}", activate.display()));
    let mut command = quote_systemd(&executable);
    for arg in [
        std::ffi::OsString::from("runner"),
        std::ffi::OsString::from("--state"),
        state.into_os_string(),
        std::ffi::OsString::from("--activate"),
    ] {
        command.push(' ');
        command.push_str(&quote_systemd(&arg));
    }
    Ok(format!(
        "{}\n[Unit]\nDescription=GSManager PTY Runner\nAfter=local-fs.target\n\n[Service]\nType=exec\nUser={USER}\nGroup={USER}\nUMask=0077\nNoNewPrivileges=yes\nCapabilityBoundingSet=\nAmbientCapabilities=\nWorkingDirectory={}\nExecStart={command}\nTimeoutStopSec=30s\n",
        marker(service)?,
        systemd_path(&service.state())?,
    ))
}

fn runner_path(service: &Service) -> Result<String> {
    let activate = service.state().join("terminal-pty/activate");
    Ok(format!(
        "{}\n[Unit]\nDescription=GSManager PTY Runner activation\n\n[Path]\nPathExists={}\nUnit={SERVICE_NAME}\n\n[Install]\nWantedBy=multi-user.target\n",
        marker(service)?,
        systemd_path(&activate)?,
    ))
}

fn unit_path(name: &str) -> Result<PathBuf> {
    let path = Path::new("/etc/systemd/system").join(name);
    verify_dir(path.parent().context("systemd 单元缺少父目录")?)?;
    Ok(path)
}

fn registration(path: &Path, expected: &str) -> Result<bool> {
    if !controlled_file(path)? {
        return Ok(false);
    }
    let current = fs::read_to_string(path)
        .with_context(|| format!("无法读取 systemd 单元 {}", path.display()))?;
    ensure!(
        current == expected,
        "同名 systemd 单元不属于本安装或内容已变化，拒绝接管：{}",
        path.display()
    );
    Ok(true)
}

fn write_unit(path: &Path, content: &str) -> Result<()> {
    ensure!(
        !controlled_file(path)?,
        "拒绝覆盖已有 systemd 单元：{}",
        path.display()
    );
    let mut file = tempfile::NamedTempFile::new_in(path.parent().unwrap())?;
    use std::io::Write;
    file.write_all(content.as_bytes())?;
    file.as_file()
        .set_permissions(fs::Permissions::from_mode(0o644))?;
    file.as_file().sync_all()?;
    file.persist_noclobber(path)
        .with_context(|| format!("无法登记 systemd 单元 {}", path.display()))?;
    fs::File::open(path.parent().unwrap())?.sync_all()?;
    Ok(())
}

fn properties(name: &str) -> Result<std::collections::BTreeMap<String, String>> {
    let output = systemctl(&[
        "--no-pager",
        "show",
        "--property=LoadState,FragmentPath,DropInPaths,ActiveState,SubState,NeedDaemonReload",
        "--",
        name,
    ])?;
    Ok(String::from_utf8(output.stdout)?
        .lines()
        .filter_map(|line| line.split_once('='))
        .map(|(key, value)| (key.to_owned(), value.to_owned()))
        .collect())
}

fn check_loaded_source(
    name: &str,
    path: &Path,
    info: &std::collections::BTreeMap<String, String>,
) -> Result<()> {
    match info.get("LoadState").map(String::as_str) {
        Some("not-found") => Ok(()),
        Some("loaded") => {
            ensure!(
                info.get("FragmentPath")
                    .is_some_and(|value| value == path.to_str().unwrap())
                    && info.get("DropInPaths").is_none_or(String::is_empty),
                "systemd 实际加载的 Runner 单元与磁盘登记不匹配：{name}"
            );
            Ok(())
        }
        other => anyhow::bail!("Runner 单元加载状态无法识别：{name} {other:?}"),
    }
}

fn verify_loaded(name: &str, path: &Path) -> Result<()> {
    let info = properties(name)?;
    ensure!(
        info.get("LoadState").is_some_and(|value| value == "loaded")
            && info
                .get("FragmentPath")
                .is_some_and(|value| value == path.to_str().unwrap())
            && info.get("DropInPaths").is_none_or(String::is_empty)
            && info
                .get("NeedDaemonReload")
                .is_some_and(|value| value == "no"),
        "systemd 实际加载的 Runner 单元与本机登记不匹配：{name}"
    );
    Ok(())
}

fn wants_link() -> Result<bool> {
    let path = Path::new(WANTS_PATH);
    let parent = path.parent().unwrap();
    if !parent.exists() {
        return Ok(false);
    }
    verify_dir(parent)?;
    match fs::symlink_metadata(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error).context("不能核对 Runner path 开机启动链接"),
        Ok(meta) => {
            ensure!(
                meta.file_type().is_symlink()
                    && meta.uid() == 0
                    && fs::read_link(path)? == Path::new(WANT_TARGET),
                "Runner path 开机启动项不属于本安装，拒绝接管"
            );
            Ok(true)
        }
    }
}

pub(super) fn ensure_registered(service: &Service) -> Result<()> {
    require_admin()?;
    manager()?;
    let expected_service = runner_service(service)?;
    let expected_path = runner_path(service)?;
    let service_file = unit_path("gsm-agent-pty-runner.service")?;
    let path_file = unit_path("gsm-agent-pty-runner.path")?;
    let has_service = registration(&service_file, &expected_service)?;
    let has_path = registration(&path_file, &expected_path)?;
    ensure!(
        has_service == has_path,
        "Runner systemd 单元登记不完整；拒绝自动接管"
    );
    let state = properties(SERVICE_NAME)?;
    let path_state = properties(PATH_NAME)?;
    if !has_service {
        ensure!(
            state
                .get("LoadState")
                .is_some_and(|value| value == "not-found")
                && path_state
                    .get("LoadState")
                    .is_some_and(|value| value == "not-found"),
            "同名 Runner systemd 单元已由其他来源加载，拒绝接管"
        );
        ensure!(!wants_link()?, "存在非本安装的 Runner path 启动链接");
        write_unit(&service_file, &expected_service)?;
        if let Err(error) = write_unit(&path_file, &expected_path) {
            fs::remove_file(&service_file)?;
            return Err(error);
        }
    } else {
        check_loaded_source(SERVICE_NAME, &service_file, &state)?;
        check_loaded_source(PATH_NAME, &path_file, &path_state)?;
    }
    systemctl(&["daemon-reload"])?;
    verify_loaded(SERVICE_NAME, &service_file)?;
    verify_loaded(PATH_NAME, &path_file)?;
    let wants_parent = Path::new(WANTS_PATH).parent().unwrap();
    create_dir(wants_parent, 0o755)?;
    if !wants_link()? {
        std::os::unix::fs::symlink(WANT_TARGET, WANTS_PATH)
            .context("无法登记 Runner path 开机启动链接")?;
        fs::File::open(wants_parent)?.sync_all()?;
        systemctl(&["daemon-reload"])?;
    }
    systemctl(&["start", "--", PATH_NAME])?;
    let active = properties(PATH_NAME)?;
    ensure!(
        active
            .get("ActiveState")
            .is_some_and(|value| value == "active")
            && active
                .get("SubState")
                .is_some_and(|value| { matches!(value.as_str(), "waiting" | "running") }),
        "Runner path 未进入等待激活状态"
    );
    Ok(())
}

fn owned_unit(name: &str, path: &Path, expected: &str) -> Result<bool> {
    if !registration(path, expected)? {
        let state = properties(name)?;
        ensure!(
            state
                .get("LoadState")
                .is_some_and(|value| value == "not-found"),
            "Runner 单元文件缺失但 systemd 仍加载同名单元，拒绝操作：{name}"
        );
        return Ok(false);
    }
    let info = properties(name)?;
    check_loaded_source(name, path, &info)?;
    ensure!(
        info.get("LoadState")
            .is_some_and(|state| state == "not-found")
            || info
                .get("NeedDaemonReload")
                .is_some_and(|state| state == "no"),
        "Runner 单元文件与 systemd 已加载的内容不一致：{name}",
    );
    Ok(true)
}

fn remove_activation(service: &Service) -> Result<()> {
    let dir = service.state().join("terminal-pty");
    match fs::symlink_metadata(&dir) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
        Ok(meta) => ensure!(
            meta.is_dir()
                && meta.uid() == account(false)?.0
                && meta.gid() == account(false)?.1
                && meta.mode() & 0o077 == 0,
            "Runner 激活目录不属于专用服务账户，拒绝清理"
        ),
    }
    for name in ["activate", "activate.marker"] {
        let path = dir.join(name);
        match fs::symlink_metadata(&path) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => (),
            Err(error) => return Err(error.into()),
            Ok(meta) => {
                ensure!(
                    meta.is_file()
                        && meta.uid() == account(false)?.0
                        && meta.gid() == account(false)?.1
                        && meta.mode() & 0o022 == 0,
                    "Runner 激活文件类型、归属或权限不匹配，拒绝清理：{}",
                    path.display()
                );
                fs::remove_file(&path)?;
            }
        }
    }
    Ok(())
}

pub(super) fn unregister(service: &Service) -> Result<()> {
    require_admin()?;
    manager()?;
    let service_file = unit_path("gsm-agent-pty-runner.service")?;
    let path_file = unit_path("gsm-agent-pty-runner.path")?;
    let has_service = owned_unit(SERVICE_NAME, &service_file, &runner_service(service)?)?;
    let has_path = owned_unit(PATH_NAME, &path_file, &runner_path(service)?)?;
    ensure!(
        has_service == has_path,
        "Runner systemd 单元登记不完整；拒绝卸载"
    );
    if !has_service {
        remove_activation(service)?;
        return Ok(());
    }
    if wants_link()? {
        fs::remove_file(WANTS_PATH)?;
        fs::File::open(Path::new(WANTS_PATH).parent().unwrap())?.sync_all()?;
    }
    for name in [PATH_NAME, SERVICE_NAME] {
        if properties(name)?
            .get("LoadState")
            .is_some_and(|state| state == "not-found")
        {
            continue;
        }
        systemctl(&["stop", "--", name])?;
        let state = properties(name)?;
        ensure!(
            state
                .get("LoadState")
                .is_some_and(|value| value == "not-found")
                || state
                    .get("ActiveState")
                    .is_some_and(|value| matches!(value.as_str(), "inactive" | "failed")),
            "Runner 单元未确认停止，拒绝删除登记：{name}"
        );
    }
    remove_activation(service)?;
    ensure!(
        registration(&path_file, &runner_path(service)?)?,
        "Runner path 单元登记变化"
    );
    ensure!(
        registration(&service_file, &runner_service(service)?)?,
        "Runner service 单元登记变化"
    );
    fs::remove_file(&path_file)?;
    fs::remove_file(&service_file)?;
    let _ = systemctl(&["reset-failed", "--", PATH_NAME]);
    let _ = systemctl(&["reset-failed", "--", SERVICE_NAME]);
    systemctl(&["daemon-reload"])?;
    for name in [PATH_NAME, SERVICE_NAME] {
        ensure!(
            properties(name)?
                .get("LoadState")
                .is_some_and(|value| value == "not-found"),
            "systemd 仍加载已卸载的 Runner 单元：{name}"
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Service {
        Service::new(
            Path::new("/opt/GSManager with spaces"),
            "127.0.0.1:36650".parse().unwrap(),
            None,
            Transport::Https,
        )
        .unwrap()
    }

    #[test]
    fn units_watch_exact_activation_file_and_are_independent_of_agent() -> Result<()> {
        let service = sample();
        let path = runner_path(&service)?;
        let unit = runner_service(&service)?;
        assert!(path.contains("PathExists=/opt/GSManager with spaces/state/terminal-pty/activate"));
        assert!(path.contains("Unit=gsm-agent-pty-runner.service"));
        assert!(unit.contains("/state/terminal-pty/activate\" \"runner\" \"--state\""));
        assert!(unit.contains("\"--activate\""));
        assert!(!unit.contains("PartOf="));
        assert!(!unit.contains("BindsTo="));
        assert!(unit.contains("User=_gsm_agent\nGroup=_gsm_agent\n"));
        Ok(())
    }

    #[test]
    fn generated_service_and_path_units_parse_escaped_activation_path() -> Result<()> {
        let executable = match tool("systemd-analyze") {
            Ok(path) => path,
            Err(_) => return Ok(()),
        };
        let temp = tempfile::tempdir_in(std::env::current_dir()?)?;
        let root = temp.path().join("runner root %n $HOME ; 中文");
        let activation = root.join("state/terminal-pty");
        fs::create_dir_all(&activation)?;
        fs::copy(tool("true")?, activation.join("activate"))?;
        fs::set_permissions(
            activation.join("activate"),
            fs::Permissions::from_mode(0o755),
        )?;
        let service = Service::new(&root, "127.0.0.1:36650".parse()?, None, Transport::Https)?;
        let service_file = temp.path().join("gsm-agent-pty-runner.service");
        let path_file = temp.path().join("gsm-agent-pty-runner.path");
        let service_text = runner_service(&service)?;
        let path_text = runner_path(&service)?;
        assert!(service_text.lines().any(|line| {
            line.starts_with("WorkingDirectory=/")
                && line.ends_with("/runner root %%n $HOME ; 中文/state")
        }));
        assert!(path_text.lines().any(|line| {
            line.starts_with("PathExists=/")
                && line.ends_with("/runner root %%n $HOME ; 中文/state/terminal-pty/activate")
        }));
        fs::write(&service_file, service_text)?;
        fs::write(&path_file, path_text)?;
        let output = Command::new(executable)
            .args(["verify", "--man=no"])
            .arg(&service_file)
            .arg(&path_file)
            .output()?;
        ensure!(
            output.status.success(),
            "systemd 拒绝生成的 Runner 单元：{}",
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(())
    }

    #[test]
    fn runner_unit_registration_tracks_install_root_not_network_settings() -> Result<()> {
        let service = sample();
        let expected = marker(&service)?;
        let changed_network = Service::new(
            service.root(),
            "127.0.0.1:36651".parse().unwrap(),
            Some("https://node.example:36651"),
            Transport::Https,
        )?;
        let other_root = Service::new(
            Path::new("/opt/other"),
            service.listen(),
            None,
            Transport::Https,
        )?;
        assert_eq!(expected, marker(&changed_network)?);
        assert_ne!(expected, marker(&other_root)?);
        Ok(())
    }
}
