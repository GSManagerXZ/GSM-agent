use gsm_plugin_sdk::{Action, CallError, Hooks, PluginConfig, serve_with_hooks};
use serde::{Deserialize, Serialize};
use serde_json::json;
use uuid::Uuid;

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct IdentityConfig {
    label: String,
}

fn validate(config: &IdentityConfig) -> anyhow::Result<()> {
    anyhow::ensure!(
        !config.label.trim().is_empty() && config.label.chars().count() <= 128,
        "label must have 1-128 characters and contain non-whitespace"
    );
    Ok(())
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> anyhow::Result<()> {
    let start_id = Uuid::new_v4().to_string();
    let config = PluginConfig::new(IdentityConfig {
        label: "default".into(),
    });
    let hooks =
        Hooks::default().with_config_reload(config.clone(), validate, |old, new| async move {
            if old.label != new.label {
                eprintln!("INFO identity label changed");
            }
            Ok(())
        });
    eprintln!("INFO identity worker starting");
    serve_with_hooks(
        "demo.identity",
        env!("CARGO_PKG_VERSION"),
        vec![Action {
            name: "identity".into(),
            input_schema:
                json!({"type":"object","title":"\u{8fdb}\u{7a0b}\u{6807}\u{8bc6}","properties":{}})
                    .as_object()
                    .unwrap()
                    .clone(),
            output_schema: json!({"type":"object","properties":{"workerId":{"type":"string"},"label":{"type":"string"}}})
                .as_object()
                .unwrap()
                .clone(),
        }],
        move |call| {
            let start_id = start_id.clone();
            let config = config.current();
            async move {
                if call.action != "identity" {
                    return Err(CallError::unknown_action());
                }
                Ok(json!({"workerId":start_id,"label":config.label}).as_object().unwrap().clone())
            }
        },
        hooks,
    )
    .await
}
