mod actions;
mod activation;
mod attach;
mod link;

use anyhow::{Context, Result};
use gsm_plugin_sdk::{Hooks, StreamMethod, serve_with_streams};
use std::{
    path::{Path, PathBuf},
    sync::{Arc, OnceLock},
};

const PLUGIN_ID: &str = "terminal.pty";

pub async fn run() -> Result<()> {
    let directory = std::env::var_os("GSM_NODE_STATE_DIRECTORY")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .context("宿主未提供节点状态目录")?;
    let link = Arc::new(OnceLock::<link::Link>::new());
    let start = link.clone();
    let action_link = link.clone();
    let (published, monitor) = tokio::sync::oneshot::channel();
    let service = serve_with_streams(
        PLUGIN_ID,
        env!("CARGO_PKG_VERSION"),
        actions::declarations(),
        vec!["create".into(), "stop".into()],
        vec![StreamMethod::TerminalAttach],
        move |call, context| {
            let link = action_link.clone();
            async move {
                actions::invoke(link.get().expect("Ready 前已绑定 Runner"), call, context).await
            }
        },
        move |_, payload, peer| {
            let link = link.clone();
            async move {
                attach::serve(link.get().expect("Ready 前已绑定 Runner"), payload, peer).await
            }
        },
        Hooks::default().on_start(move || async move {
            let ready = activation::start(&directory).await?;
            start
                .set(ready.clone())
                .map_err(|_| anyhow::anyhow!("Runner 已绑定"))?;
            let _ = published.send(ready);
            Ok(())
        }),
    );
    let health = async {
        match monitor.await {
            Ok(ready) => ready.monitor().await,
            // 由 SDK 完成 StartupFailed 回包，不用监测任务提前终止它。
            Err(_) => std::future::pending().await,
        }
    };
    tokio::select! {
        result = service => result,
        result = health => result,
    }
}

pub async fn owner(mode: &str, state: &Path) -> Result<()> {
    activation::owner(mode, state).await
}
