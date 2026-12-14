#[cfg(windows)]
use anyhow::Context;
use anyhow::{Result, ensure};
use gsm_release_package::policy::PluginPolicy;
use std::{
    io::IsTerminal,
    path::Path,
    time::{Duration, Instant},
};

#[cfg(target_os = "linux")]
pub(crate) const PANEL_ENV: &str = "GSM_PANEL_PLUGIN_POLICY_PATH";
pub(crate) const DISABLE_ARG: &str = "--disable-unsigned-plugins";

#[derive(Clone, Copy)]
pub(crate) enum Target {
    Agent,
    Panel,
}

pub(crate) fn panel_locked(root: &Path) -> Result<bool> {
    #[cfg(target_os = "linux")]
    return gsm_release_package::policy::linux::read_flag(
        root,
        gsm_release_package::policy::linux::LOCK_FILE,
        b"locked-v1\n",
    );
    #[cfg(windows)]
    gsm_release_package::policy::windows::read_lock(
        gsm_release_package::policy::windows::Target::Panel,
        root,
    )
}

pub(crate) fn lock(target: Target, root: &Path) -> Result<()> {
    #[cfg(target_os = "linux")]
    {
        match target {
            Target::Agent => {
                PluginPolicy::read(root)?;
            }
            Target::Panel => {
                panel_locked(root)?;
            }
        }
        gsm_release_package::policy::linux::lock(root)?;
    }
    #[cfg(windows)]
    {
        let already = match target {
            Target::Agent => PluginPolicy::read(root)?.locked,
            Target::Panel => panel_locked(root)?,
        };
        if !already {
            crate::platform::write_policy_lock(target, &root.canonicalize()?)?;
        }
        ensure!(
            match target {
                Target::Agent => PluginPolicy::read(root)?.locked,
                Target::Panel => panel_locked(root)?,
            },
            "未能核实部署锁"
        );
    }
    println!("已核实所选组件的宿主部署锁；此入口不提供解除。");
    Ok(())
}

pub(crate) fn set_agent_exception(
    root: &Path,
    enabled: bool,
    confirmation: Option<EnableConfirmation>,
) -> Result<()> {
    if enabled {
        ensure!(
            confirmation.is_some_and(|value| value.approved && value.ready(Instant::now())),
            "尚未在安装终端完成等待和确认"
        );
    }
    ensure!(
        std::io::stdin().is_terminal()
            && std::io::stdout().is_terminal()
            && crate::platform::is_admin()?,
        "节点签名例外只能在管理员安装器的交互终端修改；未改变设置"
    );
    #[cfg(target_os = "linux")]
    gsm_release_package::policy::linux::set_exception(root, enabled)?;
    #[cfg(windows)]
    gsm_release_package::policy::windows::write(
        gsm_release_package::policy::windows::Target::Agent,
        &root.canonicalize()?,
        Some(enabled),
    )?;
    ensure!(
        PluginPolicy::read(root)?.allow_unsigned() == enabled,
        "未能核实保存后的节点例外"
    );
    println!(
        "本机管理员已{}此节点的未签名普通插件例外；现有插件和游戏保持原状。",
        if enabled { "开启" } else { "关闭" }
    );
    Ok(())
}

pub(crate) struct EnableConfirmation {
    presented: Instant,
    approved: bool,
}

impl EnableConfirmation {
    const WAIT: Duration = Duration::from_secs(10);

    pub(crate) fn begin() -> Result<Self> {
        ensure!(
            std::io::stdin().is_terminal()
                && std::io::stdout().is_terminal()
                && crate::platform::is_admin()?,
            "开启例外需要管理员安装器交互终端；请重新打开入口，不能使用重定向或无人值守参数"
        );
        Ok(Self {
            presented: Instant::now(),
            approved: false,
        })
    }

    fn ready(&self, now: Instant) -> bool {
        now.saturating_duration_since(self.presented) >= Self::WAIT
    }

    pub(crate) fn wait(&self) {
        std::thread::sleep(Self::WAIT.saturating_sub(self.presented.elapsed()));
    }

    pub(crate) fn approve(mut self) -> Result<Self> {
        ensure!(self.ready(Instant::now()), "开启例外的十秒等待期尚未结束");
        self.approved = true;
        Ok(self)
    }
}

#[cfg(windows)]
pub(crate) const LOCK_HELPER: &str = "--write-plugin-policy-lock";

#[cfg(windows)]
pub(crate) fn elevated_lock(args: impl IntoIterator<Item = std::ffi::OsString>) -> Result<()> {
    use gsm_release_package::policy::windows::{self, Target};
    let mut args = args.into_iter();
    let target = match args.next().as_deref().and_then(|v| v.to_str()) {
        Some("agent") => Target::Agent,
        Some("panel") => Target::Panel,
        _ => anyhow::bail!("未知部署锁组件"),
    };
    let root = args.next().context("缺少部署锁安装路径")?;
    ensure!(
        args.next().is_none() && crate::platform::is_admin()?,
        "配置部署锁需要受信本机管理员授权且只接受一个目标目录"
    );
    windows::write(target, Path::new(&root), None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn confirmation_boundary_is_monotonic_and_requires_full_ten_seconds() {
        let start = Instant::now();
        let challenge = EnableConfirmation {
            presented: start,
            approved: false,
        };
        assert!(!challenge.ready(start + Duration::from_millis(9999)));
        assert!(challenge.ready(start + Duration::from_millis(10_000)));
        assert!(!challenge.approved);
    }
}
