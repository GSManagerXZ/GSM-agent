use crate::{
    config::{self, Config},
    service::Service,
};
use gsm_plugin_sdk::{Action, BridgeCapability, Hooks, serve_with_tasks};
use serde_json::{Value, json};
use std::{path::PathBuf, sync::Arc};

pub(crate) const ID: &str = "minecraft.deployment";
pub(crate) const DEPLOY: &str = "deployment.run";
pub(crate) const TASKS: &[&str] = &[DEPLOY];

pub async fn run() -> anyhow::Result<()> {
    let state = std::env::var_os("GSM_NODE_STATE_DIRECTORY")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .ok_or_else(|| anyhow::anyhow!("Agent 未提供节点状态目录"))?;
    let config = config::handle();
    let service = Arc::new(Service::open(state, config.clone())?);
    serve_with_tasks(
        ID,
        env!("CARGO_PKG_VERSION"),
        declarations(),
        TASKS.iter().map(|action| (*action).into()).collect(),
        move |call, context| {
            let service = service.clone();
            async move { service.handle(call, context).await }
        },
        Hooks::default()
            .with_bridge_imports(imports())
            .with_config(config, Config::validate)
            .with_cooperative_task_cancellation([DEPLOY]),
    )
    .await
}

fn imports() -> Vec<BridgeCapability> {
    vec![
        gsm_network_sdk::import(),
        crate::docker::import(),
        BridgeCapability {
            provider_id: "process.native".into(),
            contract: "gsm.jdk-guard".into(),
            version: 1,
            operations: vec!["jdkProbe".into()],
        },
        BridgeCapability {
            provider_id: "process.native".into(),
            // 权宜之计：不能用 instance.save 探测（会创建实例），故暂借 process.native 的
            // steam.deployment.maintenance 作为通用健康检查契约的临时替代；未来请求通用 health.check。
            // 只用于只读存活探测，不通过它启动、读取或停止任何实例。
            contract: "steam.deployment.maintenance".into(),
            version: 1,
            operations: vec!["check".into()],
        },
    ]
}

fn declarations() -> Vec<Action> {
    let core = json!({"enum": ["vanilla", "paper", "fabric", "forge"]});
    let maybe_string = json!({"type": ["string", "null"]});
    let path = json!({"type": "string", "minLength": 1, "description": "节点上的绝对路径"});
    let memory = json!({
        "type": "object",
        "required": ["minMb", "maxMb"],
        "properties": {
            "minMb": {"type": "integer", "minimum": 128, "maximum": 262144},
            "maxMb": {"type": "integer", "minimum": 128, "maximum": 262144}
        },
        "additionalProperties": false
    });
    let server = json!({
        "type": ["object", "null"],
        "required": ["port", "onlineMode", "maxPlayers", "motd", "levelName"],
        "properties": {
            "port": {"type": "integer", "minimum": 1, "maximum": 65535},
            "onlineMode": {"type": "boolean"},
            "maxPlayers": {"type": "integer", "minimum": 1, "maximum": 1000},
            "motd": {"type": "string", "maxLength": 128},
            "levelName": {"type": "string", "maxLength": 64}
        },
        "additionalProperties": false
    });
    let request = schema(
        json!({
            "core": core.clone(),
            "minecraftVersion": {"type": "string", "pattern": "^[0-9][0-9A-Za-z._+-]{0,31}$"},
            "build": maybe_string.clone(),
            "directory": path.clone(),
            "acceptEula": {"type": "boolean", "default": false},
            "memory": memory,
            "server": server,
            "javaPath": maybe_string.clone(),
            "runtime":{"oneOf":[
                schema(json!({"kind":{"const":"managedJdk"},"environmentId":{"type":"string","format":"uuid"}}), &["kind","environmentId"]),
                schema(json!({"kind":{"const":"image"},"engineId":{"type":"string","minLength":1,"maxLength":256},"expectedImageId":{"type":"string","pattern":"^sha256:[0-9a-f]{64}$"}}), &["kind","engineId","expectedImageId"])
            ]},
            "instanceName": {"type": ["string", "null"], "maxLength": 64}
        }),
        &["core", "minecraftVersion", "directory", "memory"],
    );
    [
        ("environment.get", schema(json!({}), &[])),
        (
            "catalog.get",
            schema(
                json!({
                    "core": core,
                    "minecraftVersion": maybe_string.clone(),
                    "build": maybe_string
                }),
                &["core"],
            ),
        ),
        (
            "deployment.get",
            schema(json!({"directory": path}), &["directory"]),
        ),
        ("deployment.submit", request.clone()),
        (DEPLOY, request),
    ]
    .into_iter()
    .map(|(name, input)| Action {
        name: name.into(),
        input_schema: input.as_object().cloned().unwrap_or_default(),
        output_schema: json!({"type": "object"})
            .as_object()
            .cloned()
            .unwrap_or_default(),
    })
    .collect()
}

fn schema(properties: Value, required: &[&str]) -> Value {
    json!({
        "type": "object",
        "properties": properties,
        "required": required,
        "additionalProperties": false
    })
}
