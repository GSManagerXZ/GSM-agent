use gsm_release_package as archive;
mod install;
mod platform;
mod state;
mod transport;
mod ui;

use anyhow::{Context, Result, ensure};
use std::{ffi::OsStr, io::IsTerminal, path::PathBuf, process::ExitCode};

fn source_dir() -> Result<Option<PathBuf>> {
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
    ensure!(args.next().is_none(), "安装入口参数过多");
    let directory = directory.canonicalize().context("无法定位离线包目录")?;
    ensure!(directory.is_dir(), "离线包来源不是目录");
    Ok(Some(directory))
}

fn run() -> Result<()> {
    let Some(source) = source_dir()? else {
        return Ok(());
    };
    // Linux 只从发行脚本的受保护提取流程请求权限，不 sudo 执行普通用户可改写的 ELF。
    ensure!(
        platform::is_admin()?,
        "请从同目录的正式安装入口运行：bash gsm-setup.sh；该脚本会在需要时请求权限"
    );
    ui::run(&source)
}

fn main() -> ExitCode {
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
