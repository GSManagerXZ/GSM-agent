mod activation;
#[cfg(target_os = "linux")]
mod boot;
pub mod ipc;
mod model;
mod owner;
mod pty;
mod service;
mod worker;

use anyhow::{Context, Result, bail};
use std::path::PathBuf;
use std::sync::Arc;
use uuid::Uuid;

#[derive(Debug)]
struct RunnerArgs {
    state: PathBuf,
    node_id: Option<Uuid>,
    activate: bool,
}

fn parse_runner_args(args: impl IntoIterator<Item = String>) -> Result<RunnerArgs> {
    let mut args = args.into_iter();
    let mut state = None;
    let mut node_id = None;
    let mut activate = false;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--state" => state = Some(PathBuf::from(args.next().context("--state 需要路径")?)),
            "--node-id" => {
                let encoded = args.next().context("--node-id 需要 UUID")?;
                node_id = Some(Uuid::parse_str(&encoded)?);
            }
            "--activate" if !activate => activate = true,
            _ => bail!("未知或重复 runner 参数: {arg}"),
        }
    }
    Ok(RunnerArgs {
        state: state.context("缺少 --state")?,
        node_id,
        activate,
    })
}

fn main() -> Result<()> {
    #[cfg(target_os = "linux")]
    if std::env::args_os()
        .nth(1)
        .is_some_and(|arg| arg == "container-runner")
    {
        gsm_pty_runtime::container::verify_runner()?;
    }
    run()
}

#[tokio::main]
async fn run() -> Result<()> {
    let mut args = std::env::args().skip(1);
    match args.next().as_deref() {
        Some("runner") => run_runner(parse_runner_args(args)?).await,
        #[cfg(target_os = "linux")]
        Some("container-runner") => {
            let config = parse_runner_args(args)?;
            anyhow::ensure!(
                config.activate && config.node_id.is_none(),
                "容器 PTY 必须从正式激活请求读取身份"
            );
            run_runner(config).await
        }
        Some("worker") => worker::run().await,
        Some("owner") => {
            let mode = args.next().context("owner 需要 check 或 retire")?;
            if args.next().as_deref() != Some("--state") {
                bail!("owner 需要 --state <状态目录>");
            }
            let state = args.next().map(PathBuf::from).context("--state 需要路径")?;
            if args.next().is_some() {
                bail!("owner 参数过多");
            }
            worker::owner(&mode, &state).await
        }
        Some("--version") | Some("-V") => {
            println!("{}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        Some("--help") | Some("-h") => {
            println!(
                "gsm-plugin-terminal-pty runner --state <node-state> [--node-id <uuid>] [--activate]"
            );
            println!("gsm-plugin-terminal-pty worker");
            println!("gsm-plugin-terminal-pty owner <check|retire> --state <node-state>");
            Ok(())
        }
        None => worker::run().await,
        Some(mode) => bail!("未知运行模式: {mode}"),
    }
}

async fn run_runner(config: RunnerArgs) -> Result<()> {
    #[cfg(target_os = "linux")]
    let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        .context("注册 PTY Runner 的 SIGTERM 监听失败")?;
    let node_id = match config.node_id {
        Some(node_id) => node_id,
        None => activation::read_node_identity(&config.state)?.node_id,
    };
    let mut ownership = owner::RunnerOwnership::acquire(&config.state, node_id)?;
    if config.activate {
        match activation::read_and_consume(&config.state, node_id) {
            Ok(activation) => eprintln!(
                "INFO terminal-pty activated request={} executable={}",
                activation.marker.request_id,
                activation.binary.display(),
            ),
            Err(error) => {
                ownership.set_retiring()?;
                ownership.release_cleanly()?;
                return Err(error).context("拒绝未通过身份与摘要核验的 Runner 激活请求");
            }
        }
    }
    let service = Arc::new(service::RunnerService::new(
        node_id,
        ownership.record().owner_id,
    ));
    let listener =
        ipc::Listener::bind(&config.state, node_id).context("无法安全绑定 PTY Runner 本机 IPC")?;
    ownership.set_running()?;
    #[cfg(target_os = "linux")]
    let result = tokio::select! {
        biased;
        _ = terminate.recv() => Ok(()),
        result = listener.run(Arc::clone(&service)) => result,
    };
    #[cfg(not(target_os = "linux"))]
    let result = listener.run(Arc::clone(&service)).await;
    let retiring = ownership.set_retiring();
    let shutdown = service.stop_all();
    if shutdown.is_ok() && retiring.is_ok() {
        ownership.release_cleanly()?;
    }
    result?;
    retiring?;
    shutdown
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_runner_mode_with_identity_or_explicit_node_id() {
        let node_id = Uuid::new_v4();
        let args = parse_runner_args([
            "--state".into(),
            "C:/node state".into(),
            "--node-id".into(),
            node_id.simple().to_string(),
        ])
        .expect("valid runner arguments");
        assert_eq!(args.state, PathBuf::from("C:/node state"));
        assert_eq!(args.node_id, Some(node_id));
        assert!(!args.activate);
    }

    #[test]
    fn parses_formal_activate_mode_without_explicit_node_id() {
        let args = parse_runner_args([
            "--state".into(),
            "/srv/state with spaces".into(),
            "--activate".into(),
        ])
        .expect("valid activation arguments");
        assert!(args.node_id.is_none());
        assert!(args.activate);
    }

    #[test]
    fn rejects_unknown_or_duplicate_runner_arguments() {
        assert!(parse_runner_args(["--unsafe".into()]).is_err());
        assert!(parse_runner_args(["--activate".into(), "--activate".into()]).is_err());
    }
}
