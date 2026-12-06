use super::*;

use sha2::{Digest, Sha256};

const NATIVE_MODE_FILE: &str = "process-native-systemd";
const NATIVE_MODE: &str = "gsm-process-native-systemd-v1\n";

#[derive(Clone, Copy)]
pub(super) enum Runner {
    Pty,
    Native,
}

impl Runner {
    fn unit_stem(self, service: &Service) -> String {
        match self {
            Self::Pty => "gsm-agent-pty-runner".into(),
            Self::Native => {
                // 同一受保护的安装根跨网络重配和恢复保持相同登记；初装尚无节点 UUID。
                let root: PathBuf = service.root().components().collect();
                let digest = format!("{:x}", Sha256::digest(root.as_os_str().as_bytes()));
                format!("gsm-process-native-runner-{}", &digest[..32])
            }
        }
    }

    fn directory(self) -> &'static str {
        match self {
            Self::Pty => "terminal-pty",
            Self::Native => "process-native",
        }
    }

    fn title(self) -> &'static str {
        match self {
            Self::Pty => "PTY Runner",
            Self::Native => "Native Process Runner",
        }
    }
}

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

fn runner_service(service: &Service, runner: Runner) -> Result<String> {
    let activate = service.state().join(runner.directory()).join("activate");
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
        "{}\n[Unit]\nDescription=GSManager {}\nAfter=local-fs.target\n\n[Service]\nType=exec\nUser={USER}\nGroup={USER}\nUMask=0077\nNoNewPrivileges=yes\nCapabilityBoundingSet=\nAmbientCapabilities=\nWorkingDirectory={}\nExecStart={command}\nTimeoutStopSec=30s\n",
        marker(service)?,
        runner.title(),
        systemd_path(&service.state())?,
    ))
}

fn runner_path(service: &Service, runner: Runner) -> Result<String> {
    let activate = service.state().join(runner.directory()).join("activate");
    Ok(format!(
        "{}\n[Unit]\nDescription=GSManager {} activation\n\n[Path]\nPathExists={}\nUnit={}.service\n\n[Install]\nWantedBy=multi-user.target\n",
        marker(service)?,
        runner.title(),
        systemd_path(&activate)?,
        runner.unit_stem(service),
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

fn wants_path(path_name: &str) -> PathBuf {
    Path::new("/etc/systemd/system/multi-user.target.wants").join(path_name)
}

fn wants_link(path: &Path, target: &Path) -> Result<bool> {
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
                meta.file_type().is_symlink() && meta.uid() == 0 && fs::read_link(path)? == target,
                "Runner path 开机启动项不属于本安装，拒绝接管"
            );
            Ok(true)
        }
    }
}

pub(super) fn ensure_registered(service: &Service, runner: Runner) -> Result<()> {
    require_admin()?;
    manager()?;
    let stem = runner.unit_stem(service);
    let service_name = &format!("{stem}.service");
    let path_name = &format!("{stem}.path");
    let wants = wants_path(path_name);
    let target = PathBuf::from("..").join(path_name);
    let expected_service = runner_service(service, runner)?;
    let expected_path = runner_path(service, runner)?;
    let service_file = unit_path(service_name)?;
    let path_file = unit_path(path_name)?;
    let has_service = registration(&service_file, &expected_service)?;
    let has_path = registration(&path_file, &expected_path)?;
    ensure!(
        has_service == has_path,
        "Runner systemd 单元登记不完整；拒绝自动接管"
    );
    let state = properties(service_name)?;
    let path_state = properties(path_name)?;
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
        ensure!(
            !wants_link(&wants, &target)?,
            "存在非本安装的 Runner path 启动链接"
        );
        write_unit(&service_file, &expected_service)?;
        if let Err(error) = write_unit(&path_file, &expected_path) {
            fs::remove_file(&service_file)?;
            return Err(error);
        }
    } else {
        check_loaded_source(service_name, &service_file, &state)?;
        check_loaded_source(path_name, &path_file, &path_state)?;
    }
    systemctl(&["daemon-reload"])?;
    verify_loaded(service_name, &service_file)?;
    verify_loaded(path_name, &path_file)?;
    let wants_parent = wants.parent().unwrap();
    create_dir(wants_parent, 0o755)?;
    if !wants_link(&wants, &target)? {
        std::os::unix::fs::symlink(&target, &wants).context("无法登记 Runner path 开机启动链接")?;
        fs::File::open(wants_parent)?.sync_all()?;
        systemctl(&["daemon-reload"])?;
    }
    systemctl(&["start", "--", path_name])?;
    let active = properties(path_name)?;
    ensure!(
        active
            .get("ActiveState")
            .is_some_and(|value| value == "active")
            && active
                .get("SubState")
                .is_some_and(|value| { matches!(value.as_str(), "waiting" | "running") }),
        "Runner path 未进入等待激活状态"
    );
    if matches!(runner, Runner::Native) {
        let mode = service.management().join(NATIVE_MODE_FILE);
        if !registration(&mode, NATIVE_MODE)? {
            write_unit(&mode, NATIVE_MODE)?;
        }
    }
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

fn inactive(state: &std::collections::BTreeMap<String, String>) -> bool {
    state
        .get("ActiveState")
        .is_some_and(|value| matches!(value.as_str(), "inactive" | "failed"))
}

fn stop_unit(name: &str) -> Result<()> {
    if !inactive(&properties(name)?) {
        systemctl(&["stop", "--", name])?;
    }
    ensure!(
        inactive(&properties(name)?),
        "Runner 单元未确认停止，拒绝删除登记：{name}"
    );
    Ok(())
}

fn quiesce_native(
    service_name: Option<&str>,
    path_name: Option<&str>,
    mut wait_for_exit: impl FnMut(&str) -> Result<()>,
    stop_path: impl FnOnce(&str) -> Result<()>,
) -> Result<()> {
    // 不触动仍活跃的所有者。关闭 watcher 后再核对，覆盖其间恰好开始的激活。
    if let Some(name) = service_name {
        wait_for_exit(name)?;
    }
    if let Some(name) = path_name {
        stop_path(name)?;
    }
    if let Some(name) = service_name {
        wait_for_exit(name)?;
    }
    Ok(())
}

pub(super) fn unregister(service: &Service, runner: Runner) -> Result<()> {
    require_admin()?;
    manager()?;
    let stem = runner.unit_stem(service);
    let service_name = &format!("{stem}.service");
    let path_name = &format!("{stem}.path");
    let wants = wants_path(path_name);
    let target = PathBuf::from("..").join(path_name);
    let service_file = unit_path(service_name)?;
    let path_file = unit_path(path_name)?;
    let service_text = runner_service(service, runner)?;
    let path_text = runner_path(service, runner)?;
    let has_service = owned_unit(service_name, &service_file, &service_text)?;
    let has_path = owned_unit(path_name, &path_file, &path_text)?;
    let native = matches!(runner, Runner::Native);
    let mode = service.management().join(NATIVE_MODE_FILE);
    let has_mode =
        native && service.management().try_exists()? && registration(&mode, NATIVE_MODE)?;
    if !native && !has_service && !has_path {
        return remove_activation(service);
    }
    ensure!(
        native || has_service == has_path,
        "Runner systemd 单元登记不完整；拒绝卸载"
    );
    let has_wants = wants_link(&wants, &target)?;
    ensure!(
        !has_wants || has_path || has_mode || has_service,
        "Runner path 启动链接没有匹配的安装登记"
    );
    let remove_wants = || -> Result<()> {
        if has_wants {
            fs::remove_file(&wants)?;
            fs::File::open(wants.parent().unwrap())?.sync_all()?;
        }
        Ok(())
    };
    if native {
        use std::time::{Duration, Instant};
        let deadline = Instant::now() + Duration::from_secs(10);
        quiesce_native(
            has_service.then_some(service_name.as_str()),
            has_path.then_some(path_name.as_str()),
            |name| {
                while !inactive(&properties(name)?) {
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    ensure!(
                        !remaining.is_zero(),
                        "原生 Runner 尚未确认退出，保留单元及启动登记，可重试卸载：{name}"
                    );
                    std::thread::sleep(remaining.min(Duration::from_millis(100)));
                }
                Ok(())
            },
            stop_unit,
        )?;
        remove_wants()?;
    } else {
        remove_wants()?;
        stop_unit(path_name)?;
        stop_unit(service_name)?;
        remove_activation(service)?;
    }
    for (path, expected, present) in [
        (&path_file, &path_text, has_path),
        (&service_file, &service_text, has_service),
    ] {
        if present {
            ensure!(
                registration(path, expected)?,
                "Runner 单元登记变化：{}",
                path.display()
            );
            fs::remove_file(path)?;
        }
    }
    if has_mode {
        ensure!(
            registration(&mode, NATIVE_MODE)?,
            "原生 Runner 激活模式标记已变化"
        );
        fs::remove_file(&mode)?;
        fs::File::open(service.management())?.sync_all()?;
    }
    if !has_path && !has_service {
        return Ok(());
    }
    let _ = systemctl(&["reset-failed", "--", path_name]);
    let _ = systemctl(&["reset-failed", "--", service_name]);
    systemctl(&["daemon-reload"])?;
    for name in [path_name, service_name] {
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
        let path = runner_path(&service, Runner::Pty)?;
        let unit = runner_service(&service, Runner::Pty)?;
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
    fn legacy_pty_units_match_the_head_registration_byte_for_byte() -> Result<()> {
        // 固定 R3a 原模板的实际输出；不从当前渲染器拼接期望值。
        let marker = "# GSM setup registration: {\"root\":\"/opt/GSManager with spaces\"}\n";
        let service = concat!(
            "[Unit]\nDescription=GSManager PTY Runner\nAfter=local-fs.target\n\n",
            "[Service]\nType=exec\nUser=_gsm_agent\nGroup=_gsm_agent\nUMask=0077\n",
            "NoNewPrivileges=yes\nCapabilityBoundingSet=\nAmbientCapabilities=\n",
            "WorkingDirectory=/opt/GSManager with spaces/state\n",
            r#"ExecStart=":/opt/GSManager\x20with\x20spaces/state/terminal-pty/activate" "runner" "--state" "/opt/GSManager\x20with\x20spaces/state" "--activate""#,
            "\nTimeoutStopSec=30s\n",
        );
        let path = concat!(
            "[Unit]\nDescription=GSManager PTY Runner activation\n\n[Path]\n",
            "PathExists=/opt/GSManager with spaces/state/terminal-pty/activate\n",
            "Unit=gsm-agent-pty-runner.service\n\n[Install]\nWantedBy=multi-user.target\n",
        );
        assert_eq!(
            runner_service(&sample(), Runner::Pty)?,
            format!("{marker}{service}")
        );
        assert_eq!(
            runner_path(&sample(), Runner::Pty)?,
            format!("{marker}{path}")
        );
        Ok(())
    }

    #[test]
    fn native_quiescence_never_passes_the_service_to_stop() -> Result<()> {
        use std::cell::{Cell, RefCell};
        let service = "gsm-process-native-runner-sample.service";
        let path = "gsm-process-native-runner-sample.path";
        for (failed_wait, expected) in [
            (Some(1), vec![("wait", service)]),
            (
                Some(2),
                vec![("wait", service), ("stop", path), ("wait", service)],
            ),
            (
                None,
                vec![("wait", service), ("stop", path), ("wait", service)],
            ),
        ] {
            let calls = RefCell::new(Vec::<(&str, String)>::new());
            let waits = Cell::new(0);
            let result = quiesce_native(
                Some(service),
                Some(path),
                |name| {
                    calls.borrow_mut().push(("wait", name.into()));
                    waits.set(waits.get() + 1);
                    ensure!(failed_wait != Some(waits.get()), "模拟等待超时");
                    Ok(())
                },
                |name| {
                    assert_eq!(name, path);
                    calls.borrow_mut().push(("stop", name.into()));
                    Ok(())
                },
            );
            assert_eq!(result.is_err(), failed_wait.is_some());
            assert_eq!(
                calls.into_inner(),
                expected
                    .into_iter()
                    .map(|(cmd, name)| (cmd, name.to_owned()))
                    .collect::<Vec<_>>()
            );
        }
        Ok(())
    }

    #[test]
    fn native_registration_is_separate_from_the_existing_pty_owner() -> Result<()> {
        let service = sample();
        let runner = Runner::Native;
        let stem = runner.unit_stem(&service);
        let suffix = stem.strip_prefix("gsm-process-native-runner-").unwrap();
        assert_eq!(suffix.len(), 32);
        assert!(suffix.bytes().all(|b| b.is_ascii_hexdigit()));
        let text = runner_service(&service, runner)?;
        assert!(text.contains("/state/process-native/activate\" \"runner\" \"--state\""));
        assert!(text.contains("User=_gsm_agent\nGroup=_gsm_agent\n"));
        assert!(!text.contains("PartOf="));
        assert!(!text.contains("BindsTo="));
        let path = runner_path(&service, runner)?;
        assert!(path.contains(&format!("Unit={stem}.service")));
        assert!(!path.contains("terminal-pty"));
        let other = Service::new(
            Path::new("/opt/other"),
            service.listen(),
            None,
            Transport::Https,
        )?;
        assert_ne!(stem, runner.unit_stem(&other));
        assert_eq!(Runner::Pty.unit_stem(&other), "gsm-agent-pty-runner");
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
        let service = Service::new(&root, "127.0.0.1:36650".parse()?, None, Transport::Https)?;
        for runner in [Runner::Pty, Runner::Native] {
            let activation = root.join("state").join(runner.directory());
            fs::create_dir_all(&activation)?;
            let binary = activation.join("activate");
            fs::copy(tool("true")?, &binary)?;
            fs::set_permissions(&binary, fs::Permissions::from_mode(0o755))?;
            let stem = runner.unit_stem(&service);
            let service_file = temp.path().join(format!("{stem}.service"));
            let path_file = temp.path().join(format!("{stem}.path"));
            let service_text = runner_service(&service, runner)?;
            let path_text = runner_path(&service, runner)?;
            assert!(service_text.lines().any(|line| {
                line.starts_with("WorkingDirectory=/")
                    && line.ends_with("/runner root %%n $HOME ; 中文/state")
            }));
            let suffix = format!(
                "/runner root %%n $HOME ; 中文/state/{}/activate",
                runner.directory()
            );
            assert!(
                path_text
                    .lines()
                    .any(|line| { line.starts_with("PathExists=/") && line.ends_with(&suffix) })
            );
            fs::write(&service_file, service_text)?;
            fs::write(&path_file, path_text)?;
            let output = Command::new(&executable)
                .args(["verify", "--man=no"])
                .arg(&service_file)
                .arg(&path_file)
                .output()?;
            ensure!(
                output.status.success(),
                "systemd 拒绝生成的 Runner 单元 {stem}：{}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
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
