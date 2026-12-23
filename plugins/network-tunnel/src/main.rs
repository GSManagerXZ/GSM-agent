mod frp;
mod install;
mod model;
mod process;
mod release;
mod schema;
mod service;
mod store;

use anyhow::Context;
use gsm_plugin_sdk::{Hooks, serve_with_tasks};
use std::{path::PathBuf, sync::Arc};

#[tokio::main(flavor = "current_thread")]
async fn main() -> anyhow::Result<()> {
    if matches!(std::env::args().nth(1).as_deref(), Some("-V" | "--version")) {
        println!("{}", env!("CARGO_PKG_VERSION"));
        return Ok(());
    }
    let state = PathBuf::from(
        std::env::var_os("GSM_NODE_STATE_DIRECTORY").context("缺少节点私有状态目录")?,
    )
    .canonicalize()?;
    let service = Arc::new(service::Service::new(store::directory(&state)?));
    let start = service.clone();
    let stop = service.clone();
    serve_with_tasks(
        "network.tunnel",
        env!("CARGO_PKG_VERSION"),
        schema::actions(),
        schema::TASKS.map(str::to_owned).into(),
        move |call, ctx| {
            let service = service.clone();
            async move { service.handle(call, ctx).await }
        },
        Hooks::default()
            .with_bridge_imports(vec![gsm_network_sdk::import()])
            .with_cooperative_task_cancellation(schema::CLIENT_TASKS)
            .on_start(move || async move {
                process::guard_worker()?;
                start.start()
            })
            .on_stop(move || async move { stop.stop().await }),
    )
    .await
}
