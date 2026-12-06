mod actions;
mod transfer;

use anyhow::Result;
use gsm_plugin_sdk::{Hooks, serve_with_tasks};

const PLUGIN: &str = "tools.file-probe";

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    serve_with_tasks(
        PLUGIN,
        env!("CARGO_PKG_VERSION"),
        actions::catalog(),
        vec![actions::FILE_TASK.into()],
        actions::dispatch,
        Hooks::default()
            .with_bridge_imports(vec![gsm_file_sdk::import()])
            .with_cooperative_task_cancellation([actions::FILE_TASK]),
    )
    .await
}
