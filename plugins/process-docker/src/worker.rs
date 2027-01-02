use crate::steam_helper::minecraft;
use crate::{
    PLUGIN_ID,
    model::{Fault, Lifecycle, Save, Settings, Target},
    owner,
    reconcile::Service,
    resources, terminal,
};
use anyhow::{Context, Result, ensure};
use gsm_plugin_sdk::{
    Action, BridgeCapability, BridgeError, Call, Hooks, Object, PluginConfig, StreamCode,
    StreamError, StreamMethod, TaskContext,
    resource::{RESOURCE_GET_ACTION, ResourceQuery},
    serve_with_streams,
};
use gsm_steam_maintenance::protocol::{
    HELPER, HELPER_OPERATIONS, MAINTENANCE, MAINTENANCE_OPERATIONS, VERSION,
};
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::{Value, json};
use std::{
    path::{Path, PathBuf},
    sync::{Arc, OnceLock},
};
use uuid::Uuid;

const ASYNC: &[&str] = &[
    "image.pull",
    "image.remove",
    "instance.start",
    "instance.stop",
    "instance.kill",
    "instance.restart",
    "instance.delete",
    "instance.deleteKeepData",
    "instance.deleteOwned",
];

pub async fn main() -> Result<()> {
    let mut args = std::env::args_os().skip(1);
    match args.next().as_deref().and_then(|v| v.to_str()) {
        Some("owner") => {
            let mode = args
                .next()
                .and_then(|v| v.into_string().ok())
                .context("缺少 owner 子命令")?;
            ensure!(
                args.next().is_some_and(|v| v == "--state"),
                "owner 需要 --state"
            );
            let path = args.next().map(PathBuf::from).context("缺少节点状态路径")?;
            ensure!(args.next().is_none(), "owner 参数过多");
            owner::run(&mode, &path).await
        }
        Some("--version" | "-V") => {
            println!("{}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        Some("worker") | None => {
            ensure!(args.next().is_none(), "Worker 参数过多");
            let state = std::env::var_os("GSM_NODE_STATE_DIRECTORY")
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
                .context("宿主未传入节点状态目录")?;
            run(&state).await
        }
        _ => anyhow::bail!("未知 Docker 插件运行模式"),
    }
}

async fn run(state: &Path) -> Result<()> {
    let state = state.to_owned();
    let service = Arc::new(OnceLock::<Arc<Service>>::new());
    let initial = service.clone();
    let actions = service.clone();
    let bridge_service = service.clone();
    let config = PluginConfig::new(Settings::default());
    let loaded_config = config.clone();
    let hooks = Hooks::default()
        .with_bridge_exports(
            [
                (HELPER, HELPER_OPERATIONS),
                (MAINTENANCE, MAINTENANCE_OPERATIONS),
                (minecraft::CONTRACT, minecraft::OPS),
            ]
            .into_iter()
            .map(|(contract, operations)| BridgeCapability {
                provider_id: PLUGIN_ID.into(),
                contract: contract.into(),
                version: VERSION,
                operations: operations
                    .iter()
                    .map(|operation| (*operation).into())
                    .collect(),
            })
            .collect(),
            move |operation, input, stream| {
                let bridge_service = bridge_service.clone();
                async move {
                    let service = bridge_service
                        .get()
                        .ok_or_else(|| BridgeError::new("unavailable", "Docker Worker 未初始化"))?;
                    if minecraft::OPS.contains(&operation.as_str()) {
                        minecraft::bridge(service, &operation, input, stream).await
                    } else if operation == "check" {
                        service.steam_bridge(&operation, input, stream).await
                    } else {
                        crate::steam_helper::bridge(service, &operation, input, stream).await
                    }
                }
            },
        )
        .with_config(config, Settings::validate)
        .on_start(move || async move {
            let implementation = Arc::new(Service::new(&state, &loaded_config.current())?);
            implementation.startup().await?;
            // 监督器在服务可用后启动：随 Agent 自启动 + 崩溃重启，不阻塞 Worker 退出。
            let boot_id = std::env::var("GSM_AGENT_BOOT_ID").unwrap_or_default();
            crate::supervisor::spawn(Arc::clone(&implementation), boot_id);
            initial
                .set(implementation)
                .map_err(|_| anyhow::anyhow!("Docker Worker 已初始化"))
        });
    serve_with_streams(
        PLUGIN_ID,
        env!("CARGO_PKG_VERSION"),
        declarations(),
        ASYNC.iter().map(|s| (*s).into()).collect(),
        vec![StreamMethod::TerminalAttach, StreamMethod::ResourceWatch],
        move |call, context| {
            let actions = actions.clone();
            async move {
                let service = actions
                    .get()
                    .ok_or_else(|| Fault::unavailable("Docker Worker 未初始化"))?;
                dispatch(service, call, context).await.map_err(Into::into)
            }
        },
        move |method, first, peer| {
            let service = service.clone();
            async move {
                let service = service.get().ok_or_else(|| StreamError {
                    code: StreamCode::Unavailable,
                    message: "Docker Worker 未初始化".into(),
                })?;
                match method {
                    StreamMethod::TerminalAttach => terminal::serve(service, first, peer).await,
                    StreamMethod::ResourceWatch => resources::serve(service, first, peer).await,
                    _ => Err(StreamError {
                        code: StreamCode::Unavailable,
                        message: "Docker Worker 不提供此流方法".into(),
                    }),
                }
            }
        },
        hooks,
    )
    .await
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Key {
    instance_id: Uuid,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Task {
    task_id: String,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Empty {}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct InspectImage {
    reference: String,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct StopTarget {
    instance_id: Uuid,
    run_id: Uuid,
    #[serde(default)]
    stop_input: String,
    #[serde(default)]
    graceful_only: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct EventsSave {
    instance_id: Uuid,
    events: crate::events::EventPolicy,
    #[serde(default)]
    reset_circuit: bool,
}

fn lifecycle_target(kind: Lifecycle, input: Value) -> Result<Target, Fault> {
    match kind {
        Lifecycle::Stop => {
            let stop: StopTarget = parse(input)?;
            if stop.graceful_only && stop.stop_input.is_empty() {
                return Err(Fault::unavailable(
                    "未配置正常退出输入，未调用可能自动强杀的 Engine 停止；请核对实例配置",
                ));
            }
            Ok(Target {
                instance_id: stop.instance_id,
                run_id: Some(stop.run_id),
                stop_input: stop.stop_input,
            })
        }
        Lifecycle::Restart | Lifecycle::Kill => parse(input),
        _ => Ok(Target {
            instance_id: parse::<Key>(input)?.instance_id,
            run_id: None,
            stop_input: String::new(),
        }),
    }
}

async fn dispatch(service: &Service, call: Call, context: TaskContext) -> Result<Object, Fault> {
    if ASYNC.contains(&call.action.as_str()) != context.task_id.is_some() {
        return Err(Fault::invalid("生命周期必须通过宿主持久任务执行"));
    }
    let input = Value::Object(call.input);
    let response = match call.action.as_str() {
        "instance.controlCapabilities" => {
            let _: Empty = parse(input)?;
            json!({"storageQuotaVersion":1})
        }
        "instance.list" => {
            let _: Empty = parse(input)?;
            service.query(None).await?
        }
        "instance.get" => {
            let key: Key = parse(input)?;
            service.query(Some(key.instance_id)).await?
        }
        "instance.save" => service.save_with_image(save_input(input)?).await?,
        RESOURCE_GET_ACTION => service.resources(parse::<ResourceQuery>(input)?).await?,
        "engine.probe" => {
            let _: Empty = parse(input)?;
            service.probe_environment().await?
        }
        "image.pull" => service.pull_image(parse(input)?, &context).await?,
        "image.inspect" => {
            let request: InspectImage = parse(input)?;
            service.inspect_image(&request.reference).await?
        }
        "image.remove" => service.remove_image(parse(input)?).await?,
        "image.list" => {
            let _: Empty = parse(input)?;
            service.images().await?
        }
        "instance.operation" => {
            let task: Task = parse(input)?;
            service.operation(&task.task_id, &context.tasks).await?
        }
        "instance.forceStop" => {
            let target: Target = parse(input)?;
            let run = target.run_id.ok_or_else(|| Fault::invalid("缺少 runId"))?;
            // 原正常停机任务已经保存手动停止意图；短控制不能改动其他代次。
            service
                .stop_control
                .request(target.instance_id, run)
                .await?;
            json!({"accepted":true})
        }
        "instance.events.get" => {
            let key: Key = parse(input)?;
            service.events_get(key.instance_id)?
        }
        "instance.events.save" => {
            let save: EventsSave = parse(events_save_input(input)?)?;
            service.events_save(save.instance_id, save.events, save.reset_circuit)?
        }
        "instance.start"
        | "instance.stop"
        | "instance.kill"
        | "instance.restart"
        | "instance.delete"
        | "instance.deleteKeepData"
        | "instance.deleteOwned" => {
            let kind = match call.action.as_str() {
                "instance.start" => Lifecycle::Start,
                "instance.stop" => Lifecycle::Stop,
                "instance.kill" => Lifecycle::Kill,
                "instance.restart" => Lifecycle::Restart,
                "instance.deleteKeepData" => Lifecycle::DeleteKeepData,
                "instance.deleteOwned" => Lifecycle::DeleteOwned,
                _ => Lifecycle::Delete,
            };
            let task = context
                .task_id
                .as_deref()
                .ok_or_else(|| Fault::invalid("缺少任务 ID"))?;
            let target = lifecycle_target(kind, input)?;
            service
                .lifecycle(task, kind, target, &context.tasks)
                .await?
        }
        _ => return Err(Fault::missing("Docker 动作不存在")),
    };
    response
        .as_object()
        .cloned()
        .ok_or_else(|| Fault::internal("Docker 操作回执不是对象"))
}
fn save_input(input: Value) -> Result<Save, Fault> {
    if input
        .get("createId")
        .is_some_and(|id| !id.is_string() || input.get("instanceId").is_some())
    {
        return Err(Fault::invalid(
            "createId 必须为 UUID 字符串且不能与 instanceId 同时提交",
        ));
    }
    for field in ["expectedEngineId", "expectedImageId"] {
        if input.get(field).is_some_and(|value| !value.is_string()) {
            return Err(Fault::invalid("预期 Engine 和镜像 ID 必须为字符串"));
        }
    }
    parse(input)
}
fn events_save_input(mut input: Value) -> Result<Value, Fault> {
    // Struct 数字全是浮点；只归一化事件请求中的四个整数字段。
    for field in [
        "/events/crashRestart/delaySeconds",
        "/events/crashRestart/maxRetries",
        "/events/crashRestart/stableWindowSeconds",
        "/events/autoStart/delaySeconds",
    ] {
        if let Some(value) = input.pointer_mut(field) {
            let number = value
                .as_f64()
                .filter(|n| (0.0..=f64::from(u32::MAX)).contains(n) && n.fract() == 0.0)
                .ok_or_else(|| {
                    Fault::invalid(format!(
                        "事件策略字段 {field} 须为非负整数且不超过 {}",
                        u32::MAX
                    ))
                })?;
            *value = Value::from(number as u32);
        }
    }
    Ok(input)
}

fn parse<T: DeserializeOwned>(value: Value) -> Result<T, Fault> {
    serde_json::from_value(value).map_err(|e| Fault::invalid(format!("Docker 参数无效：{e}")))
}
fn schema(required: &[&str], props: Value) -> Value {
    json!({"type":"object","additionalProperties":false,"required":required,"properties":props})
}
fn declarations() -> Vec<Action> {
    let id = json!({"type":"string","format":"uuid"});
    let picked = schema(&["instanceId"], json!({"instanceId":id}));
    let targeted = schema(
        &["instanceId", "runId"],
        json!({"instanceId":id,"runId":id}),
    );
    let stop = schema(
        &["instanceId", "runId"],
        json!({"instanceId":id,"runId":id,"gracefulOnly":{"type":"boolean","default":false,"description":"仅正常退出：必须提供非空 stopInput，不回退至 Engine 停止。"},"stopInput":{"type":"string","maxLength":4096,"description":"主终端原样输入，UTF-8 不超过 4096 字节且不含空字符；Ctrl+C 传单字节 0x03，不附加回车。留空默认使用 Engine 停止。"}}),
    );
    let port = schema(
        &["hostPort", "containerPort"],
        json!({"hostPort":{"type":"integer","minimum":1,"maximum":65535},"containerPort":{"type":"integer","minimum":1,"maximum":65535},"hostIp":{"type":"string"},"protocol":{"enum":["tcp","udp"],"default":"tcp"}}),
    );
    let mount = schema(
        &["source", "target"],
        json!({"source":{"type":"string"},"target":{"type":"string"},"readOnly":{"type":"boolean"}}),
    );
    let decimal = json!({"type":"string","pattern":"^[0-9]{1,20}$"});
    let positive = json!({"type":"integer","minimum":1,"maximum":u32::MAX});
    let limits = schema(
        &[],
        json!({"cpuMillicores":positive,"memoryBytes":decimal,"taskLimit":positive}),
    );
    let config = schema(
        &["mode", "image"],
        json!({"mode":{"enum":["docker"]},"image":{"type":"string","minLength":1},"args":{"type":"array","items":{"type":"string"}},"mounts":{"type":"array","items":mount},"ports":{"type":"array","items":port},"limits":limits,"cpuCores":crate::model::cpu::schema(u16::MAX),"networkMode":{"type":"string","enum":["bridge","host"],"default":"bridge","description":"编辑省略保留原模式；host 不允许端口映射。"},"env":{"type":"object","propertyNames":{"minLength":1},"additionalProperties":{"type":"string"}},"workingDir":{"type":"string","minLength":1}}),
    );
    let sample = schema(
        &["sampledAtUnixMs"],
        json!({
            "sampledAtUnixMs":decimal,"cpuPercent":{"type":"number","minimum":0},
            "memoryBytes":decimal,"memoryKind":{"type":"string"},"taskCount":decimal,"taskKind":{"type":"string"},
            "rxBytes":decimal,"txBytes":decimal,"readBytes":decimal,"writeBytes":decimal,"limits":limits,
        }),
    );
    let state = json!({"enum":["stopped","starting","running","stopping","exited","unknown"]});
    let run = json!({"type":"object","required":["runId","mode","state","containerId"],"properties":{"runId":id,"mode":{"enum":["docker"]},"state":state,"containerId":{"type":"string"}}});
    let instance = json!({"type":"object","required":["instanceId","name","revision","state","config"],"properties":{"instanceId":id,"name":{"type":"string"},"revision":{"type":"integer"},"state":state,"config":config,"run":run,"runningLimits":limits,"stopMode":{"enum":["forced","exited"]}}});
    let deleted = json!({"type":"object","required":["instanceId","deleted"],"properties":{"instanceId":id,"deleted":{"type":"boolean"}}});
    let image = json!({"type":"object","required":["id","tags"],"properties":{"id":{"type":"string"},"tags":{"type":"array","items":{"type":"string"}}}});
    let event_policy = schema(
        &[],
        json!({
            "crashRestart": schema(&[], json!({
                "enabled":{"type":"boolean","default":false},
                "condition":{"enum":["on_failure","always"],"default":"on_failure"},
                "delaySeconds":{"type":"integer","minimum":1,"maximum":300,"default":3},
                "maxRetries":{"type":"integer","minimum":0,"maximum":20,"default":3},
                "stableWindowSeconds":{"type":"integer","minimum":10,"maximum":3600,"default":60},
            })),
            "autoStart": schema(&[], json!({
                "enabled":{"type":"boolean","default":false},
                "delaySeconds":{"type":"integer","minimum":0,"maximum":300,"default":0},
            })),
        }),
    );
    let event_state = schema(
        &["crashRetries", "circuitOpen"],
        json!({
            "crashRetries":{"type":"integer","minimum":0},
            "circuitOpen":{"type":"boolean"},
            "circuitReason":{"type":["string","null"]},
            "pendingRestartAtMs":{"type":["integer","null"]},
            "lastEvent":{"type":["object","null"],"required":["kind","atMs","outcome","message"],"properties":{
                "kind":{"enum":["crash_restart","auto_start"]},
                "atMs":{"type":"integer","minimum":0},
                "outcome":{"enum":["restarted","started","circuit_open","failed","skipped"]},
                "attempt":{"type":["integer","null"]},
                "exitCode":{"type":["integer","null"]},
                "signal":{"type":["string","null"]},
                "message":{"type":"string"},
            }},
        }),
    );
    let event_view = schema(
        &["instanceId", "events", "eventState"],
        json!({"instanceId":id,"events":event_policy,"eventState":event_state}),
    );
    let engine_id = json!({"type":"string","minLength":1,"maxLength":256});
    let reference = json!({"type":"string","minLength":3,"maxLength":384});
    let image_id = json!({"type":"string","pattern":"^sha256:[0-9a-f]{64}$"});
    let mut save_schema = schema(
        &["name", "config"],
        json!({"instanceId":id,"createId":{"type":"string","format":"uuid","not":{"const":"00000000-0000-0000-0000-000000000000"},"description":"仅创建：指定未使用的非全零实例 ID，不可与 instanceId 同传。"},"name":{"type":"string","minLength":1},"config":config,
            "expectedEngineId":engine_id,"expectedImageId":image_id}),
    );
    save_schema["not"] = json!({"required":["instanceId","createId"]});
    save_schema["if"] =
        json!({"anyOf":[{"required":["expectedEngineId"]},{"required":["expectedImageId"]}]});
    save_schema["then"] = json!({"required":["createId","expectedEngineId","expectedImageId"]});
    let mut pull = schema(
        &["reference"],
        json!({
            "reference":reference,
            "update":{"type":"boolean","default":false},"engineId":engine_id
        }),
    );
    pull["if"] = json!({"required":["update"],"properties":{"update":{"const":true}}});
    pull["then"] = json!({"required":["engineId"]});
    [
        ("instance.list", schema(&[], json!({})), json!({"type":"object","required":["instances"],"properties":{"instances":{"type":"array","items":instance}}})),
        ("instance.controlCapabilities", schema(&[], json!({})), schema(&["storageQuotaVersion"], json!({"storageQuotaVersion":{"type":"integer"}}))),
        ("instance.get", picked.clone(), instance.clone()),
        ("instance.events.get", picked.clone(), event_view.clone()),
        ("instance.events.save", schema(&["instanceId", "events"], json!({"instanceId":id,"events":event_policy,"resetCircuit":{"type":"boolean","default":false}})), event_view),
        ("instance.save", save_schema, instance.clone()),
        ("instance.delete", picked.clone(), deleted.clone()),
        ("instance.start", picked, instance.clone()),
        ("instance.stop", stop, instance.clone()),
        ("instance.kill", targeted.clone(), instance.clone()),
        ("instance.forceStop", targeted.clone(), schema(&["accepted"], json!({"accepted":{"const":true}}))),
        ("instance.restart", targeted.clone(), instance.clone()),
        ("instance.deleteKeepData", schema(&["instanceId"], json!({"instanceId":id})), deleted.clone()),
        ("instance.deleteOwned", schema(&["instanceId"], json!({"instanceId":id})), schema(&["instanceId","deleted","containerRemoved","journalDirectoriesRemoved"], json!({"instanceId":id,"deleted":{"const":true},"containerRemoved":{"type":"boolean"},"journalDirectoriesRemoved":{"type":"integer"}}))),
        (RESOURCE_GET_ACTION, targeted, sample),
        ("instance.operation", schema(&["taskId"], json!({"taskId":{"type":"string","minLength":1}})), json!({"type":"object","anyOf":[instance,deleted]})),
        ("engine.probe",schema(&[],json!({})),json!({"type":"object","required":["ready","status"],"properties":{"ready":{"type":"boolean"},"status":{"type":"string"},"engineId":engine_id,"registryMirrors":{"type":"array","items":{"type":"string"}},"linuxAmd64":{"type":"boolean"}}})),
        ("image.pull",pull,schema(&["reference","id","platform","alreadyInstalled","updated","digests"],json!({"reference":{"type":"string"},"id":{"type":"string"},"platform":{"const":"linux/amd64"},"alreadyInstalled":{"type":"boolean"},"updated":{"type":"boolean"},"digests":{"type":"array","items":{"type":"string"}}}))),
        ("image.inspect",schema(&["reference"],json!({"reference":reference})),schema(&["reference","engineId","id","os","architecture"],json!({"reference":reference,"engineId":engine_id,"id":image_id,"os":{"const":"linux"},"architecture":{"const":"amd64"}}))),
        ("image.remove",schema(&["reference","engineId","expectedImageId"],json!({"reference":reference,"engineId":engine_id,"expectedImageId":image_id})),schema(&["reference","engineId","id","removed"],json!({"reference":{"type":"string"},"engineId":engine_id,"id":{"type":"string"},"removed":{"const":true}}))),
        ("image.list", schema(&[], json!({})),  json!({"type":"object","required":["images"],"properties":{"images":{"type":"array","items":image}}})),
    ].into_iter().map(|(name,input,output)| Action { name: name.into(), input_schema: input.as_object().unwrap().clone(), output_schema: output.as_object().unwrap().clone() }).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn image_inspect_only_accepts_a_reference_and_is_synchronous() {
        let action = declarations()
            .into_iter()
            .find(|a| a.name == "image.inspect")
            .unwrap();
        assert!(!ASYNC.contains(&action.name.as_str()));
        assert_eq!(action.input_schema["required"], json!(["reference"]));
        assert_eq!(
            action.output_schema["required"],
            json!(["reference", "engineId", "id", "os", "architecture"])
        );
        assert!(parse::<InspectImage>(json!({"reference":"ubuntu:22.04","update":true})).is_err());
    }

    #[test]
    fn image_update_is_discoverable_on_existing_task() {
        let action = declarations()
            .into_iter()
            .find(|a| a.name == "image.pull")
            .unwrap();
        assert!(ASYNC.contains(&action.name.as_str()));
        assert_eq!(action.input_schema["required"], json!(["reference"]));
        assert_eq!(
            action.input_schema["properties"]["update"]["type"],
            "boolean"
        );
        assert_eq!(
            action.input_schema["properties"]["engineId"]["type"],
            "string"
        );
        assert_eq!(
            action.output_schema["properties"]["updated"]["type"],
            "boolean"
        );
    }

    #[tokio::test]
    async fn image_remove_shares_tag_lock_with_update_and_store_lock_with_saving() {
        let tmp = tempfile::tempdir().unwrap();
        use std::os::unix::fs::PermissionsExt;
        let dir = tmp.path();
        let node_file = dir.join("node-identity.json");
        std::fs::write(&node_file, json!({"nodeId":Uuid::new_v4()}).to_string()).unwrap();
        std::fs::set_permissions(&node_file, std::fs::Permissions::from_mode(0o600)).unwrap();
        let service = Service::new(
            dir,
            &Settings {
                socket_path: dir.join("unused.sock"),
            },
        )
        .unwrap();
        let reference = "org/app:v1";
        let request = || crate::image::Remove {
            reference: reference.into(),
            engine_id: "engine".into(),
            expected_image_id: format!("sha256:{}", "a".repeat(64)),
        };
        let tag = crate::image::lock(dir, "docker.io/org/app:v1").unwrap();
        assert!(
            service
                .remove_image(request())
                .await
                .unwrap_err()
                .message
                .contains("[IMAGE_BUSY]")
        );
        drop(tag);
        let store = service.store.lock().unwrap();
        assert!(
            service
                .remove_image(request())
                .await
                .unwrap_err()
                .message
                .contains("[IMAGE_BUSY]")
        );
        drop(store);
    }

    #[test]
    fn create_id_is_advertised_by_sync_save() {
        let action = declarations()
            .into_iter()
            .find(|action| action.name == "instance.save")
            .unwrap();
        assert!(!ASYNC.contains(&action.name.as_str()));
        assert_eq!(
            action.input_schema["properties"]["createId"]["type"],
            "string"
        );
        assert_eq!(
            action.input_schema["properties"]["createId"]["format"],
            "uuid"
        );
        assert_eq!(action.input_schema["required"], json!(["name", "config"]));
        assert_eq!(
            action.input_schema["not"]["required"],
            json!(["instanceId", "createId"])
        );
    }

    #[tokio::test]
    async fn create_id_is_create_only_and_reconciles_by_instance_get() {
        use gsm_plugin_sdk::{CallCode, CallError};
        use gsm_steam_maintenance::{Lease, Scope, Store};
        use std::os::unix::fs::PermissionsExt;

        let root = tempfile::tempdir().unwrap();
        let node_file = root.path().join("node-identity.json");
        std::fs::write(&node_file, json!({"nodeId":Uuid::new_v4()}).to_string()).unwrap();
        std::fs::set_permissions(&node_file, std::fs::Permissions::from_mode(0o600)).unwrap();
        let settings = Settings {
            socket_path: root.path().join("unused.sock"),
        };
        let service = Service::new(root.path(), &settings).unwrap();
        let other = Service::new(root.path(), &settings).unwrap();
        let save = |input| service.save(save_input(input)?);
        let invalid = |input| {
            assert!(matches!(
                CallError::from(save(input).unwrap_err()).code,
                CallCode::InvalidArgument
            ))
        };
        let id = Uuid::new_v4();
        let work = root.path().join("work");
        std::fs::create_dir(&work).unwrap();
        let separate = root.path().join("other");
        std::fs::create_dir(&separate).unwrap();
        let legacy = json!({"name":"legacy","config":{"mode":"docker","image":"fixture","mounts":[{"source":work,"target":"/data","readOnly":false}]}});
        let mut request = legacy.clone();
        for bad in [json!(Uuid::nil()), json!("bad"), json!(null), json!(17)] {
            request["createId"] = bad;
            invalid(request.clone());
        }
        request["createId"] = json!(id);
        request["instanceId"] = json!(null);
        invalid(request.clone());
        request.as_object_mut().unwrap().remove("instanceId");
        request["config"]["image"] = json!("");
        invalid(request.clone());
        request["config"] = legacy["config"].clone();

        let steam = Store::new(root.path());
        for (instance, path) in [(Some(id), &separate), (None, &work)] {
            let target = Scope::capture(path).unwrap();
            let task = Uuid::new_v4();
            steam
                .lock()
                .unwrap()
                .claim(Lease {
                    task,
                    instance,
                    scope: target.clone(),
                })
                .unwrap();
            assert!(save(request.clone()).unwrap_err().is_unavailable());
            assert!(matches!(
                CallError::from(service.query(Some(id)).await.unwrap_err()).code,
                CallCode::NotFound
            ));
            steam.lock().unwrap().release(task, &target).unwrap();
        }

        let ready = std::sync::Barrier::new(3);
        let submit = |provider: &Service, name| {
            let mut request = request.clone();
            request["name"] = json!(name);
            ready.wait();
            provider.save(save_input(request).unwrap())
        };
        let (first, second) = std::thread::scope(|scope| {
            let first = scope.spawn(|| submit(&service, "first"));
            let second = scope.spawn(|| submit(&other, "second"));
            ready.wait();
            (first.join().unwrap(), second.join().unwrap())
        });
        let saved = match (first, second) {
            (Ok(saved), Err(_)) | (Err(_), Ok(saved)) => saved,
            outcome => panic!("必须只有一次创建成功：{outcome:?}"),
        };
        assert_eq!(saved["instanceId"], json!(id));
        assert_eq!(saved["revision"], 1);
        assert_eq!(saved["state"], "stopped");
        assert!(saved["run"].is_null());
        for name in [saved["name"].clone(), json!("changed")] {
            request["name"] = name;
            let rejected = save(request.clone()).unwrap_err();
            assert!(matches!(
                CallError::from(rejected).code,
                CallCode::InvalidArgument
            ));
        }
        assert_eq!(other.query(Some(id)).await.unwrap(), saved);

        let mut old = legacy;
        old["instanceId"] = json!(null);
        let generated = save(old.clone()).unwrap();
        assert_ne!(generated["instanceId"], json!(id));
        old["instanceId"] = generated["instanceId"].clone();
        old["name"] = json!("edited");
        let edited = save(old).unwrap();
        assert_eq!(edited["instanceId"], generated["instanceId"]);
        assert_eq!(edited["revision"], 2);
    }

    #[tokio::test]
    async fn event_save_decoder_accepts_exact_wire_integers() {
        use gsm_plugin_sdk::{HostFrame, read_frame, write_frame};

        async fn decode(input: Value) -> Result<EventsSave, Fault> {
            let (mut tx, mut rx) = tokio::io::duplex(4096);
            write_frame(
                &mut tx,
                &HostFrame::Call {
                    sequence: 1,
                    request_id: "events".into(),
                    action: "instance.events.save".into(),
                    input: input.as_object().unwrap().clone(),
                    task_id: None,
                    task_generation: None,
                },
            )
            .await
            .unwrap();
            let Some(HostFrame::Call { input, .. }) = read_frame(&mut rx).await.unwrap() else {
                panic!("缺少事件调用帧");
            };
            parse(events_save_input(Value::Object(input))?)
        }

        let mut input = json!({"instanceId":Uuid::new_v4(),"events":{
            "crashRestart":{"delaySeconds":3.0,"maxRetries":3.0,"stableWindowSeconds":60.0},
            "autoStart":{"delaySeconds":0.0}
        }});
        let integer = json!({"crashRestart":{"enabled":false,"condition":"on_failure",
            "delaySeconds":3,"maxRetries":3,"stableWindowSeconds":60},
            "autoStart":{"enabled":false,"delaySeconds":0}});
        assert_eq!(
            serde_json::to_value(decode(input.clone()).await.unwrap().events).unwrap(),
            integer
        );
        for invalid in [
            json!(1.0_f64.next_down()),
            json!(3.5),
            json!(-1.0),
            json!("3"),
            json!(null),
            json!(f64::from(u32::MAX) + 1.0),
        ] {
            input["events"]["crashRestart"]["delaySeconds"] = invalid;
            assert!(decode(input.clone()).await.is_err());
        }
        input["events"] = integer;
        assert!(decode(input).await.unwrap().events.validate().is_ok());
    }

    #[test]
    fn only_stop_accepts_optional_string_input_with_utf8_byte_limit() {
        let mut params = json!({"instanceId":Uuid::new_v4(),"runId":Uuid::new_v4()});
        let omitted = lifecycle_target(Lifecycle::Stop, params.clone()).unwrap();
        params["stopInput"] = json!("");
        let empty = lifecycle_target(Lifecycle::Stop, params.clone()).unwrap();
        let legacy = json!({"instanceId":omitted.instance_id,"runId":omitted.run_id});
        assert_eq!(serde_json::to_value(&omitted).unwrap(), legacy);
        assert_eq!(serde_json::to_value(&empty).unwrap(), legacy);
        assert!(lifecycle_target(Lifecycle::Restart, params.clone()).is_err());
        assert!(parse::<Target>(params.clone()).is_err());
        params["gracefulOnly"] = json!(true);
        assert!(lifecycle_target(Lifecycle::Stop, params.clone()).is_err());
        params["stopInput"] = json!("\u{3}");
        assert_eq!(
            lifecycle_target(Lifecycle::Stop, params.clone())
                .unwrap()
                .stop_input
                .as_bytes(),
            &[3]
        );
        params["stopInput"] = json!(null);
        assert!(lifecycle_target(Lifecycle::Stop, params.clone()).is_err());
        params["stopInput"] = json!(false);
        assert!(lifecycle_target(Lifecycle::Stop, params.clone()).is_err());
        for (input, allowed) in [
            (format!("{}\r", "中".repeat(1365)), true),
            (format!("{}\r\r", "中".repeat(1365)), false),
            ("stop\0\r".into(), false),
        ] {
            params["stopInput"] = json!(input);
            let target = lifecycle_target(Lifecycle::Stop, params.clone()).unwrap();
            assert_eq!(target.validate_stop_input().is_ok(), allowed);
        }
        for action in declarations() {
            if action.name == "instance.save" {
                let schema = &action.input_schema["properties"]["config"]["properties"];
                assert_eq!(schema["cpuCores"]["items"]["type"], "integer");
                assert_eq!(schema["networkMode"]["enum"], json!(["bridge", "host"]));
            }
            let has_field = action.input_schema["properties"].get("stopInput").is_some();
            assert_eq!(has_field, action.name == "instance.stop");
            if has_field {
                assert!(ASYNC.contains(&action.name.as_str()));
                assert_eq!(
                    action.input_schema["properties"]["stopInput"]["type"],
                    "string"
                );
                assert_eq!(
                    action.input_schema["required"],
                    json!(["instanceId", "runId"])
                );
            }
        }
    }
}
