mod action;

use gsm_plugin_sdk::{CallError, Hooks, serve_with_tasks};
use serde_json::{Value, json};
use std::time::Duration;

#[tokio::main(flavor = "current_thread")]
async fn main() -> anyhow::Result<()> {
    serve_with_tasks(
        "demo.echo",
        env!("CARGO_PKG_VERSION"),
        ["echo", action::DELAYED, action::SUBMIT]
            .into_iter()
            .map(action::schema)
            .collect(),
        vec![action::DELAYED.into()],
        |call, context| async move {
            match call.action.as_str() {
                "echo" => {
                    let (output, delay) = action::echo(call.input)?;
                    if delay != 0 {
                        return Err(CallError::invalid("use echo.delayed for nonzero delayMs"));
                    }
                    Ok(output)
                }
                action::DELAYED if context.task_id.is_some() => {
                    let (output, delay) = action::echo(call.input)?;
                    tokio::time::sleep(Duration::from_millis(delay)).await;
                    Ok(output)
                }
                action::SUBMIT => {
                    action::echo(call.input.clone())?;
                    let task = context
                        .tasks
                        .submit(action::DELAYED, call.request_id, call.input)
                        .await
                        .map_err(|error| CallError {
                            code: gsm_plugin_sdk::CallCode::Internal,
                            message: error.message,
                        })?;
                    let snapshot = serde_json::to_value(task)
                        .map_err(|_| CallError::invalid("invalid task status"))?;
                    let Value::Object(mut receipt) =
                        json!({"taskId": snapshot["taskId"], "state": snapshot["state"]})
                    else {
                        unreachable!();
                    };
                    Ok(std::mem::take(&mut receipt))
                }
                _ => Err(CallError::unknown_action()),
            }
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
