mod action;

use gsm_plugin_sdk::{CallError, serve};
use std::time::Duration;

#[tokio::main(flavor = "current_thread")]
async fn main() -> anyhow::Result<()> {
    eprintln!("INFO echo worker starting");
    serve(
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
    )
    .await
}
