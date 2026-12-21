use gsm_release_package as archive;
mod install;
mod package_updater;
mod panel;
mod panel_updater;
mod platform;
mod plugin_policy;
mod state;
mod transport;
mod ui;

use anyhow::{Context, Result, ensure};
use std::{ffi::OsStr, io::IsTerminal, path::PathBuf, process::ExitCode};

const HELP: &str = "GSManager 离线安装与管理\n将离线包放在安装入口旁。--disable-plugin-mode 为所选组件持久启用标准部署；--disable-unsigned-plugins 为所选组件独立锁定未签名插件例外。";

fn source_dir() -> Result<Option<(PathBuf, Vec<std::ffi::OsString>)>> {
    let mut args = std::env::args_os().skip(1).peekable();
    let directory = match args.peek() {
        None => std::env::current_exe()?
            .parent()
            .context("安装入口没有父目录")?
            .to_owned(),
        Some(arg) if arg == OsStr::new("--source-dir") => {
            args.next();
            PathBuf::from(args.next().context("--source-dir 需要一个目录")?)
        }
        #[cfg(windows)]
        Some(arg)
            if arg == OsStr::new(plugin_policy::DISABLE_ARG)
                || arg == OsStr::new(plugin_policy::STANDARD_ARG) =>
        {
            std::env::current_exe()?
                .parent()
                .context("安装入口没有父目录")?
                .to_owned()
        }
        Some(arg) if arg == OsStr::new("--help") || arg == OsStr::new("-h") => {
            println!("{HELP}");
            return Ok(None);
        }
        Some(arg) => anyhow::bail!("未知参数：{}", arg.to_string_lossy()),
    };
    let rest: Vec<std::ffi::OsString> = args.collect();
    if rest.len() == 1 && (rest[0] == OsStr::new("--help") || rest[0] == OsStr::new("-h")) {
        println!("{HELP}");
        return Ok(None);
    }
    let directory = directory.canonicalize().context("无法定位离线包目录")?;
    ensure!(directory.is_dir(), "离线包来源不是目录");
    Ok(Some((directory, rest)))
}

fn run() -> Result<()> {
    let Some((source, args)) = source_dir()? else {
        return Ok(());
    };
    // Linux 只从发行脚本的受保护提取流程请求权限，不 sudo 执行普通用户可改写的 ELF。
    #[cfg(target_os = "linux")]
    ensure!(
        platform::is_admin()?,
        "请从同目录的正式安装入口运行：bash gsm-setup.sh；该脚本会在需要时请求权限"
    );
    #[cfg(windows)]
    {
        let theme = ui::term::Theme::detect();
        match platform::is_admin() {
            Ok(true) => theme.warn(
                "安装器正以管理员权限运行。由本次操作启动的 Agent 及其插件也会继承管理员权限。请仅使用可信安装包、插件和客户端；不需要管理员权限时建议从普通用户窗口运行。",
            ),
            Ok(false) => (),
            Err(error) => {
                theme.warn(format!("无法确认当前 Windows 进程权限：{error:#}。仍可继续操作。"))
            }
        }
    }
    let mut policy = plugin_policy::Options::default();
    if args.iter().any(|arg| {
        arg == OsStr::new(plugin_policy::DISABLE_ARG)
            || arg == OsStr::new(plugin_policy::STANDARD_ARG)
    }) {
        for arg in &args {
            match arg.to_str() {
                Some(plugin_policy::DISABLE_ARG) if !policy.unsigned => policy.unsigned = true,
                Some(plugin_policy::STANDARD_ARG) if !policy.standard => policy.standard = true,
                _ => anyhow::bail!("未知或重复的安装策略参数：{}", arg.to_string_lossy()),
            }
        }
    } else if !args.is_empty() {
        #[cfg(target_os = "linux")]
        return platform::file_manager::development(&source, &args);
        #[cfg(not(target_os = "linux"))]
        anyhow::bail!("安装入口参数过多");
    }
    ui::run(&source, policy)
}

fn main() -> ExitCode {
    let mut args = std::env::args_os().skip(1);
    let command = args.next();
    #[cfg(windows)]
    if let Some(mode @ (platform::boot::HELPER | platform::boot::LAUNCH)) =
        command.as_deref().and_then(OsStr::to_str)
    {
        return match platform::boot::run(mode, args.collect()) {
            Ok(code) => ExitCode::from(code),
            Err(error) => {
                eprintln!("Windows 开机启动操作未完成：{error:#}");
                ExitCode::FAILURE
            }
        };
    }
    #[cfg(windows)]
    if command.as_deref().and_then(OsStr::to_str) == Some(platform::firewall::HELPER) {
        return match platform::firewall::elevated(args) {
            Ok(code) => ExitCode::from(code),
            Err(error) => {
                eprintln!("Windows 防火墙操作未完成：{error:#}");
                ExitCode::FAILURE
            }
        };
    }
    #[cfg(windows)]
    if command.as_deref().and_then(OsStr::to_str) == Some(plugin_policy::LOCK_HELPER) {
        return match plugin_policy::elevated_lock(args) {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("部署锁未完成：{error:#}");
                ExitCode::FAILURE
            }
        };
    }
    let entry = match command.as_deref().and_then(OsStr::to_str) {
        Some(archive::maintenance::UPDATER_COMMAND) => {
            Some(package_updater::run as fn() -> Result<()>)
        }
        Some(panel_updater::COMMAND) => Some(panel_updater::run as fn() -> Result<()>),
        _ => None,
    };
    if let Some(execute) = entry {
        return match if args.next().is_none() {
            execute()
        } else {
            Err(anyhow::anyhow!("更新执行器不接受其他参数"))
        } {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("更新执行未完成：{error:#}");
                ExitCode::FAILURE
            }
        };
    }
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            let theme = ui::term::Theme::detect();
            theme.error(format!("操作未完成：{error:#}"));
            if cfg!(windows) && std::io::stdin().is_terminal() && std::io::stdout().is_terminal() {
                eprintln!("{}", theme.muted("按回车键关闭窗口..."));
                let _ = std::io::stdin().read_line(&mut String::new());
            }
            ExitCode::FAILURE
        }
    }
}
