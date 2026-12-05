use gsm_plugin_sdk::{Action, CallError, serve};
use serde_json::json;
use uuid::Uuid;

#[tokio::main(flavor = "current_thread")]
async fn main() -> anyhow::Result<()> {
    let start_id = Uuid::new_v4().to_string();
    eprintln!("INFO identity worker starting");
    serve(
        "demo.identity",
        env!("CARGO_PKG_VERSION"),
        vec![Action {
            name: "identity".into(),
            input_schema:
                json!({"type":"object","title":"\u{8fdb}\u{7a0b}\u{6807}\u{8bc6}","properties":{}})
                    .as_object()
                    .unwrap()
                    .clone(),
            output_schema: json!({"type":"object","properties":{"workerId":{"type":"string"}}})
                .as_object()
                .unwrap()
                .clone(),
        }],
        move |call| {
            let start_id = start_id.clone();
            async move {
                if call.action != "identity" {
                    return Err(CallError::unknown_action());
                }
                Ok(json!({"workerId":start_id}).as_object().unwrap().clone())
            }
        },
    )
    .await
}
