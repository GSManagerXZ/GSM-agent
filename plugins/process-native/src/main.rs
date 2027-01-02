mod activation;
mod events;
mod ipc;
mod model;
mod platform;
mod resource;
mod run_logs;
mod service;
#[path = "../../storage_gate.rs"]
mod storage_gate;
mod store;
mod terminal;
mod wire;
mod worker;

use anyhow::{Context, Result, bail, ensure};
use std::path::PathBuf;
use uuid::Uuid;

const PLUGIN_ID: &str = "process.native";
const PROTOCOL_VERSION: u32 = 1;

fn main() -> Result<()> {
    #[cfg(target_os = "linux")]
    if std::env::args_os()
        .nth(1)
        .is_some_and(|arg| arg == "container-runner")
    {
        gsm_pty_runtime::container::verify_runner()?;
    }
    #[cfg(windows)]
    if std::env::args_os()
        .nth(1)
        .is_some_and(|arg| arg == "--interrupt-helper")
    {
        platform::interrupt_helper(std::env::args_os().skip(2));
    }
    run()
}

#[tokio::main]
async fn run() -> Result<()> {
    let mut args = std::env::args_os().skip(1);
    match args.next().as_deref().and_then(|arg| arg.to_str()) {
        None | Some("worker") => worker::run().await,
        Some("runner" | "container-runner") => {
            let container = std::env::args_os()
                .nth(1)
                .is_some_and(|arg| arg == "container-runner");
            #[cfg(not(target_os = "linux"))]
            ensure!(!container, "容器 Runner 仅支持 Linux");
            let mut state = None;
            let mut node = None;
            let mut activate = false;
            let mut dev_request = None;
            while let Some(arg) = args.next() {
                match arg.to_str() {
                    Some("--state") if state.is_none() => {
                        state = Some(PathBuf::from(args.next().context("--state 需要目录")?))
                    }
                    Some("--node-id") if node.is_none() => {
                        let value = args.next().context("--node-id 需要 UUID")?;
                        node = Some(Uuid::parse_str(
                            value.to_str().context("节点 UUID 不是 UTF-8")?,
                        )?);
                    }
                    Some("--dev-request") if dev_request.is_none() => {
                        let value = args.next().context("--dev-request 需要 UUID")?;
                        dev_request = Some(Uuid::parse_str(
                            value.to_str().context("请求 UUID 不是 UTF-8")?,
                        )?);
                    }
                    Some("--activate") if !activate => activate = true,
                    _ => bail!("未知或重复的 Runner 参数：{arg:?}"),
                }
            }
            ensure!(
                !activate || (node.is_none() && dev_request.is_none()),
                "正式激活必须从持久节点身份取 UUID"
            );
            ensure!(
                !container || activate,
                "容器 Runner 必须通过正式激活请求启动"
            );
            activation::run(&state.context("缺少 --state")?, node, activate, dev_request).await
        }
        Some("owner") => {
            let mode = args.next().context("owner 需要 check 或 retire")?;
            ensure!(
                args.next().is_some_and(|arg| arg == "--state"),
                "owner 需要 --state <目录>"
            );
            let state = PathBuf::from(args.next().context("--state 需要目录")?);
            ensure!(args.next().is_none(), "owner 参数过多");
            activation::owner_command(mode.to_str().context("无效的 owner 子命令")?, &state).await
        }
        Some("--help" | "-h") => {
            println!(
                "gsm-plugin-process-native runner --state <node-state> [--node-id <uuid> | --activate]\ngsm-plugin-process-native owner <check|retire> --state <node-state>"
            );
            Ok(())
        }
        Some("--version" | "-V") => {
            println!("{}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        Some(mode) => bail!("未知运行模式：{mode}"),
    }
}
