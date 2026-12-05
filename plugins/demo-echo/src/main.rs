mod action;

use gsm_plugin_sdk::{CallError, Hooks, serve_with_hooks};
use std::time::Duration;

#[tokio::main(flavor = "current_thread")]
async fn main() -> anyhow::Result<()> {
    serve_with_hooks(
        "demo.echo",
        env!("CARGO_PKG_VERSION"),
        vec![action::schema()],
        |call| async move {
            if call.action != "echo" {
                return Err(CallError::unknown_action());
            }
            let (output, delay_ms) = action::echo(call.input)?;
            if delay_ms > 0 {
                tokio::time::sleep(Duration::from_millis(delay_ms)).await;
            }
            Ok(output)
        },
        Hooks::default()
            .on_start(|| async {
                eprintln!("INFO echo worker on_start completed");
                Ok(())
            })
            .on_stop(|| async {
                eprintln!("INFO echo worker on_stop completed");
                Ok(())
            }),
    )
    .await
}
