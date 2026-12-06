use super::*;

pub(super) const DIRECTIVES: &str =
    "Delegate=cpu memory pids\nEnvironment=GSM_NATIVE_RESOURCE_DELEGATION=systemd\n";
const FLAG: &str = "GSM_NATIVE_RESOURCE_DELEGATION";
const CONTROLLERS: [&str; 3] = ["cpu", "memory", "pids"];

pub(in crate::platform) fn plan(enabled: bool) -> Result<super::NativeDelegationPlan> {
    let (delegate, note) = if !enabled {
        (
            false,
            "普通进程插件未启用，不保留安装器授予的 Runner 资源委派。",
        )
    } else if system_prerequisites()? {
        (
            true,
            "仅为本节点独立普通进程 Runner 委派 cgroup v2 的 cpu、memory、pids；不修改 Agent、PTY 或 cgroup 根权限。",
        )
    } else {
        (
            false,
            "系统未提供可用的 cgroup v2 cpu、memory、pids 控制器；保留普通进程的无限额能力。",
        )
    };
    Ok(super::NativeDelegationPlan { delegate, note })
}

fn system_prerequisites() -> Result<bool> {
    let mut uname = std::mem::MaybeUninit::<libc::utsname>::uninit();
    if unsafe { libc::uname(uname.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error()).context("无法核对 Linux 内核版本");
    }
    let uname = unsafe { uname.assume_init() };
    let release = unsafe { std::ffi::CStr::from_ptr(uname.release.as_ptr()) }.to_str()?;
    if !supported_kernel(release) {
        return Ok(false);
    }
    let mount = c"/sys/fs/cgroup";
    let mut stat = std::mem::MaybeUninit::<libc::statfs>::uninit();
    if unsafe { libc::statfs(mount.as_ptr(), stat.as_mut_ptr()) } != 0 {
        let error = io::Error::last_os_error();
        return if error.kind() == io::ErrorKind::NotFound {
            Ok(false)
        } else {
            Err(error).context("无法核对 cgroup 挂载类型")
        };
    }
    let stat = unsafe { stat.assume_init() };
    if stat.f_type as libc::c_long != libc::CGROUP2_SUPER_MAGIC as libc::c_long {
        return Ok(false);
    }
    let mut flags = std::mem::MaybeUninit::<libc::statvfs>::uninit();
    if unsafe { libc::statvfs(mount.as_ptr(), flags.as_mut_ptr()) } != 0 {
        let error = io::Error::last_os_error();
        return if error.kind() == io::ErrorKind::NotFound {
            Ok(false)
        } else {
            Err(error).context("无法核对 cgroup 挂载是否可写")
        };
    }
    if unsafe { flags.assume_init() }.f_flag & libc::ST_RDONLY != 0 {
        return Ok(false);
    }
    if !prerequisites(Path::new(mount.to_str()?))? {
        return Ok(false);
    }
    let version = checked("systemctl", &["--version"])?;
    Ok(supported_systemd(std::str::from_utf8(&version.stdout)?))
}

fn supported_systemd(version: &str) -> bool {
    version
        .lines()
        .next()
        .and_then(|line| line.strip_prefix("systemd "))
        .and_then(|line| {
            line.split(|c: char| !c.is_ascii_digit())
                .next()?
                .parse::<u32>()
                .ok()
        })
        .is_some_and(|version| version >= 236)
}

fn supported_kernel(release: &str) -> bool {
    let mut fields = release.split('.');
    let version = fields.next().and_then(|v| v.parse::<u32>().ok()).zip(
        fields
            .next()
            .and_then(|v| v.split('-').next()?.parse::<u32>().ok()),
    );
    version.is_some_and(|version| version >= (5, 14))
}

fn prerequisites(root: &Path) -> Result<bool> {
    let read = |path: &Path| -> Result<Option<String>> {
        match fs::read_to_string(path) {
            Ok(text) => Ok(Some(text)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => {
                Err(error).with_context(|| format!("无法核对 cgroup 控制器：{}", path.display()))
            }
        }
    };
    let Some(root_controllers) = read(&root.join("cgroup.controllers"))? else {
        return Ok(false);
    };
    // systemd 会在首次加载需要 CPU 等控制器的服务时，沿父级自动启用它们。
    // 未登记服务前 system.slice 不必列出 CPU；不能用初始值阻止委派本身。
    Ok(controllers_present(&root_controllers))
}

fn controllers_present(text: &str) -> bool {
    CONTROLLERS.iter().all(|controller| {
        text.split_ascii_whitespace()
            .any(|name| name == *controller)
    })
}

pub(super) fn verify(
    name: &str,
    info: &std::collections::BTreeMap<String, String>,
    expected: bool,
) -> Result<()> {
    let delegate = info.get("Delegate").map(String::as_str);
    let selected: Vec<_> = info
        .get("Environment")
        .into_iter()
        .flat_map(|env| env.split_ascii_whitespace())
        .filter(|entry| entry.split_once('=').is_some_and(|(key, _)| key == FLAG))
        .collect();
    let marker = format!("{FLAG}=systemd");
    ensure!(
        if expected {
            delegate == Some("yes") && selected == [marker.as_str()]
        } else {
            delegate == Some("no") && selected.is_empty()
        },
        "systemd 实际加载的 Runner 委派或环境标记与计划不符：{name}"
    );
    if let Some(controllers) = info.get("DelegateControllers") {
        ensure!(
            if expected {
                controllers_present(controllers)
                    && controllers.split_ascii_whitespace().count() == CONTROLLERS.len()
            } else {
                controllers.is_empty()
            },
            "systemd 报告的 Runner 委派控制器与计划不符：{name}"
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checks_linux_release_floor_for_tree_accounting() {
        assert!(!supported_kernel("5.13.20-custom"));
        assert!(!supported_kernel("5.3.1"));
        assert!(!supported_kernel("garbled"));
        assert!(supported_kernel("5.14.0-generic"));
        assert!(supported_kernel("6.8.0-97-generic"));
    }

    #[test]
    fn requires_systemd_that_can_delegate_selected_controllers() {
        assert!(!supported_systemd("systemd 219"));
        assert!(!supported_systemd("unknown"));
        assert!(supported_systemd("systemd 236"));
        assert!(supported_systemd("systemd 255 (255.4-1ubuntu8.17)\n+PAM"));
    }

    #[test]
    fn requires_available_root_controllers_but_not_eagerly_enabled_slice() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let top = root.join("cgroup.controllers");
        let slice = root.join("system.slice");
        assert!(!prerequisites(root)?);
        fs::write(&top, "cpuset cpu memory pids io\n")?;
        assert!(prerequisites(root)?);
        fs::create_dir(&slice)?;
        fs::write(slice.join("cgroup.controllers"), "memory pids\n")?;
        assert!(prerequisites(root)?);
        fs::write(top, "cpuset memory pids\n")?;
        assert!(!prerequisites(root)?);
        Ok(())
    }

    #[test]
    fn confirms_loaded_delegation_without_accepting_a_wider_controller_set() -> Result<()> {
        let mut info = std::collections::BTreeMap::from([
            ("Delegate".into(), "yes".into()),
            ("DelegateControllers".into(), "cpu memory pids".into()),
            ("Environment".into(), format!("{FLAG}=systemd")),
        ]);
        verify("native", &info, true)?;
        assert!(verify("native", &info, false).is_err());
        info.insert("DelegateControllers".into(), "cpu memory pids io".into());
        assert!(verify("native", &info, true).is_err());
        info.remove("DelegateControllers");
        verify("native", &info, true)?;
        info.insert("Environment".into(), format!("{FLAG}=manual"));
        assert!(verify("native", &info, true).is_err());
        info.insert("Delegate".into(), "no".into());
        info.remove("Environment");
        verify("native", &info, false)?;
        Ok(())
    }
}
