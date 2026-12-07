use gsm_release_package as archive;
mod install;
mod package_updater;
mod panel;
mod panel_updater;
mod platform;
mod state;
mod transport;
mod ui;

use anyhow::{Context, Result, ensure};
use std::{ffi::OsStr, io::IsTerminal, path::PathBuf, process::ExitCode};

fn source_dir() -> Result<Option<(PathBuf, Vec<std::ffi::OsString>)>> {
    let mut args = std::env::args_os().skip(1);
    let directory = match args.next() {
        None => std::env::current_exe()?
            .parent()
            .context("安装入口没有父目录")?
            .to_owned(),
        Some(arg) if arg == OsStr::new("--source-dir") => {
            PathBuf::from(args.next().context("--source-dir 需要一个目录")?)
        }
        Some(arg) if arg == OsStr::new("--help") || arg == OsStr::new("-h") => {
            println!(
                "GSManager 离线安装与管理\n将离线包放在安装入口旁。Linux 发行脚本以 --source-dir 传入此目录。"
            );
            return Ok(None);
        }
        Some(arg) => anyhow::bail!("未知参数：{}", arg.to_string_lossy()),
    };
    let rest = args.collect();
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
    match platform::is_admin() {
        Ok(true) => eprintln!(
            "警告：安装器正以管理员权限运行。由本次操作启动的 Agent 及其插件也会继承管理员权限。只使用可信的安装包、插件和节点客户端；不需要管理员权限时，建议从非提权窗口运行。"
        ),
        Ok(false) => (),
        Err(error) => eprintln!("警告：无法确认当前 Windows 进程权限：{error:#}。可以继续操作。"),
    }
    if !args.is_empty() {
        #[cfg(target_os = "linux")]
        return platform::file_manager::development(&source, &args);
        #[cfg(not(target_os = "linux"))]
        anyhow::bail!("安装入口参数过多");
    }
    ui::run(&source)
}

fn main() -> ExitCode {
    let mut args = std::env::args_os().skip(1);
    let command = args.next();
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
            eprintln!("操作未完成：{error:#}");
            if cfg!(windows) && std::io::stdin().is_terminal() && std::io::stdout().is_terminal() {
                eprintln!("按回车关闭窗口。");
                let _ = std::io::stdin().read_line(&mut String::new());
            }
            ExitCode::FAILURE
        }
    }
}
