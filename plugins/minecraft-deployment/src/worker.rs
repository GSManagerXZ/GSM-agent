use crate::{
    config::{self, Config},
    model::ModLoader,
    service::Service,
};
use gsm_plugin_sdk::{Action, BridgeCapability, Hooks, serve_with_tasks};
use serde_json::{Value, json};
use std::{path::PathBuf, sync::Arc};

pub(crate) const ID: &str = "minecraft.deployment";
pub(crate) const DEPLOY: &str = "deployment.run";
pub(crate) const BEDROCK_DEPLOY: &str = "bedrock.deploy";
pub(crate) const TASKS: &[&str] = &[
    DEPLOY,
    BEDROCK_DEPLOY,
    "mods.list",
    "mods.install",
    "mods.reconcile",
];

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
            .with_cooperative_task_cancellation([DEPLOY, BEDROCK_DEPLOY, "mods.install"]),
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
            contract: "steam.deployment.maintenance".into(),
            version: 1,
            operations: vec!["check".into()],
        },
        BridgeCapability {
            provider_id: "process.docker".into(),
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
    let bedrock_settings = schema(
        json!({
            "serverName":{"type":"string","maxLength":64},
            "levelName":{"type":"string","maxLength":64},
            "gamemode":{"enum":["survival","creative","adventure"]},
            "difficulty":{"enum":["peaceful","easy","normal","hard"]},
            "maxPlayers":{"type":"integer","minimum":1,"maximum":1000},
            "serverPort":{"type":"integer","minimum":1,"maximum":65535},
            "serverPortV6":{"type":"integer","minimum":1,"maximum":65535},
            "transport":{"enum":["nethernet","raknet"]},
            "onlineMode":{"type":"boolean"},
            "allowCheats":{"type":"boolean"},
            "allowList":{"type":"boolean"},
            "enableLanVisibility":{"type":"boolean"}
        }),
        &[],
    );
    let bedrock_request = schema(
        json!({
            "serverVersion":{"type":"string","pattern":"^[0-9][0-9.]{0,31}$"},
            "directory":path.clone(),
            "acceptEula":{"type":"boolean"},
            "settings":bedrock_settings,
            "instanceName":{"type":["string","null"],"maxLength":64}
        }),
        &["serverVersion", "directory", "acceptEula"],
    );
    let id = json!({"type":"string","format":"uuid"});
    let text = json!({"type":"string","minLength":1});
    // 模组与插件的加载器与部署核心是两套枚举：十种加载器只决定子目录和 JAR 描述文件。
    let loaders = json!(
        ModLoader::ALL
            .into_iter()
            .map(ModLoader::name)
            .collect::<Vec<_>>()
    );
    let optional_id = json!({"type":["string","null"],"format":"uuid"});
    let optional_text = json!({"type":["string","null"],"minLength":1});
    let mut target = schema(
        json!({"instanceId":id,"revision":text,"deploymentTaskId":optional_id,"mode":{"enum":["native","pty","docker"]},"directory":path,"core":{"enum":loaders},"minecraftVersion":optional_text,"build":optional_text}),
        &["instanceId", "revision", "mode", "directory", "core"],
    );
    // 绑定原部署任务的请求仍必须带非空的版本与构建号，且核心是本节点能部署的三种；
    // 没有部署记录时由插件按动作核对。
    target["if"] = json!({"required":["deploymentTaskId"],"properties":{"deploymentTaskId":{"type":"string"}}});
    target["then"] = json!({"required":["minecraftVersion","build"],"properties":{
        "minecraftVersion":text,"build":text,"core":{"enum":["paper","fabric","forge"]}}});
    // 准备或安装发行文件必须给出非空的 Minecraft 版本，用来与发行文件精确匹配。
    let mut prepare_target = target.clone();
    prepare_target["required"] = json!([
        "instanceId",
        "revision",
        "mode",
        "directory",
        "core",
        "minecraftVersion"
    ]);
    prepare_target["properties"]["minecraftVersion"] = text.clone();
    let dep = schema(
        json!({"projectId":text,"versionId":maybe_string}),
        &["projectId"],
    );
    let deps = json!({"type":"array","items":dep,"maxItems":128});
    let file = schema(
        json!({"source":{"enum":["modrinth","curseforge"]},"projectId":text,"versionId":text,"fileId":text,"name":text,"size":{"type":"integer","minimum":1,"maximum":268435456},"algorithm":{"enum":["sha512","sha256","sha1"]},"digest":text,"minecraftVersion":text,"loader":{"enum":loaders},"serverSide":{"const":true},"required":deps,"conflicts":deps}),
        &[
            "source",
            "projectId",
            "versionId",
            "fileId",
            "name",
            "size",
            "algorithm",
            "digest",
            "minecraftVersion",
            "loader",
            "serverSide",
            "required",
            "conflicts",
        ],
    );
    [
        ("mods.list",schema(json!({"target":target}), &["target"])),
        ("mods.prepare",schema(json!({"target":prepare_target,"snapshot":text,"file":file,"url":{"type":"string","writeOnly":true,"maxLength":8192},"requestId":text}), &["target","snapshot","file","url","requestId"])),
        ("mods.install",schema(json!({"ticketId":id}), &["ticketId"])),
        ("mods.reconcile",schema(json!({"taskId":id,"requestId":text}), &["taskId","requestId"])),
        ("environment.get", schema(json!({}), &[])),
        ("bedrock.catalog", schema(json!({}), &[])),
        (BEDROCK_DEPLOY, bedrock_request.clone()),
        ("bedrock.submit", bedrock_request),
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mod_requests_accept_ten_loaders_and_optional_deployment_fields() {
        let actions = declarations();
        let action = |name: &str| {
            actions
                .iter()
                .find(|action| action.name == name)
                .unwrap()
                .input_schema
                .clone()
        };
        let loaders = json!([
            "paper",
            "spigot",
            "bukkit",
            "purpur",
            "folia",
            "leaves",
            "pufferfish",
            "fabric",
            "forge",
            "neoforge"
        ]);
        assert_eq!(
            action("mods.list")["properties"]["target"]["properties"]["core"]["enum"],
            loaders
        );
        assert_eq!(
            action("mods.prepare")["properties"]["file"]["properties"]["loader"]["enum"],
            loaders
        );
        // 服务端部署核心保持四种，不受模组加载器扩展影响。
        assert_eq!(
            action(DEPLOY)["properties"]["core"]["enum"],
            json!(["vanilla", "paper", "fabric", "forge"])
        );
        let target = &action("mods.list")["properties"]["target"];
        assert_eq!(
            target["required"],
            json!(["instanceId", "revision", "mode", "directory", "core"])
        );
        for optional in ["deploymentTaskId", "minecraftVersion", "build"] {
            assert!(
                target["properties"][optional]["type"]
                    .as_array()
                    .is_some_and(|types| types.contains(&json!("null"))),
                "{optional}"
            );
        }
        assert_eq!(target["if"]["required"], json!(["deploymentTaskId"]));
        // 带部署任务：非空字符串的版本与构建号，核心限于本节点能部署的三种。
        assert_eq!(
            target["then"]["required"],
            json!(["minecraftVersion", "build"])
        );
        assert_eq!(
            target["then"]["properties"],
            json!({"minecraftVersion":{"type":"string","minLength":1},"build":{"type":"string","minLength":1},
                "core":{"enum":["paper","fabric","forge"]}})
        );
        assert_eq!(target["additionalProperties"], false);
        assert_eq!(
            action("mods.prepare")["required"],
            json!(["target", "snapshot", "file", "url", "requestId"])
        );
        // 准备发行文件：目标必须带非空字符串的 Minecraft 版本，不能是 null。
        let prepare = &action("mods.prepare")["properties"]["target"];
        assert_eq!(
            prepare["required"],
            json!([
                "instanceId",
                "revision",
                "mode",
                "directory",
                "core",
                "minecraftVersion"
            ])
        );
        assert_eq!(
            prepare["properties"]["minecraftVersion"],
            json!({"type":"string","minLength":1})
        );
        assert_eq!(prepare["properties"]["core"]["enum"], loaders);
        assert_eq!(prepare["then"], target["then"]);
        assert_eq!(
            target["properties"]["minecraftVersion"],
            json!({"type":["string","null"],"minLength":1})
        );
    }
}
