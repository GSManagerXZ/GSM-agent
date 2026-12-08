use crate::{
    PLUGIN_ID,
    model::{Fault, Lifecycle, Save, Settings, Target},
    owner,
    reconcile::Service,
    resources, terminal,
};
use anyhow::{Context, Result, ensure};
use gsm_plugin_sdk::{
    Action, Call, Hooks, Object, PluginConfig, StreamCode, StreamError, StreamMethod, TaskContext,
    resource::{RESOURCE_GET_ACTION, ResourceQuery},
    serve_with_streams,
};
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::{Value, json};
use std::{
    path::{Path, PathBuf},
    sync::{Arc, OnceLock},
};
use uuid::Uuid;

const ASYNC: &[&str] = &[
    "instance.start",
    "instance.stop",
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
    let service = Arc::new(OnceLock::<Service>::new());
    let initial = service.clone();
    let actions = service.clone();
    let config = PluginConfig::new(Settings::default());
    let loaded_config = config.clone();
    let hooks = Hooks::default()
        .with_config(config, Settings::validate)
        .on_start(move || async move {
            let implementation = Service::new(&state, &loaded_config.current())?;
            implementation.startup().await?;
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

async fn dispatch(service: &Service, call: Call, context: TaskContext) -> Result<Object, Fault> {
    if ASYNC.contains(&call.action.as_str()) != context.task_id.is_some() {
        return Err(Fault::invalid("生命周期必须通过宿主持久任务执行"));
    }
    let input = Value::Object(call.input);
    let response = match call.action.as_str() {
        "instance.list" => {
            let _: Empty = parse(input)?;
            service.query(None).await?
        }
        "instance.get" => {
            let key: Key = parse(input)?;
            service.query(Some(key.instance_id)).await?
        }
        "instance.save" => service.save(parse::<Save>(input)?)?,
        RESOURCE_GET_ACTION => service.resources(parse::<ResourceQuery>(input)?).await?,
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
            service
                .stop_control
                .request(target.instance_id, run)
                .await?;
            json!({"accepted":true})
        }
        "instance.start"
        | "instance.stop"
        | "instance.restart"
        | "instance.delete"
        | "instance.deleteKeepData"
        | "instance.deleteOwned" => {
            let kind = match call.action.as_str() {
                "instance.start" => Lifecycle::Start,
                "instance.stop" => Lifecycle::Stop,
                "instance.restart" => Lifecycle::Restart,
                "instance.deleteKeepData" => Lifecycle::DeleteKeepData,
                "instance.deleteOwned" => Lifecycle::DeleteOwned,
                _ => Lifecycle::Delete,
            };
            let task = context
                .task_id
                .as_deref()
                .ok_or_else(|| Fault::invalid("缺少任务 ID"))?;
            let target = if matches!(
                kind,
                Lifecycle::Start
                    | Lifecycle::Delete
                    | Lifecycle::DeleteKeepData
                    | Lifecycle::DeleteOwned
            ) {
                let key: Key = parse(input)?;
                Target {
                    instance_id: key.instance_id,
                    run_id: None,
                }
            } else {
                parse(input)?
            };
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
        json!({"mode":{"enum":["docker"]},"image":{"type":"string","minLength":1},"args":{"type":"array","items":{"type":"string"}},"mounts":{"type":"array","items":mount},"ports":{"type":"array","items":port},"limits":limits,"env":{"type":"object","propertyNames":{"minLength":1},"additionalProperties":{"type":"string"}},"workingDir":{"type":"string","minLength":1}}),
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
    let instance = json!({"type":"object","required":["instanceId","name","revision","state","config"],"properties":{"instanceId":id,"name":{"type":"string"},"revision":{"type":"integer"},"state":state,"config":config,"run":run,"runningLimits":limits}});
    let deleted = json!({"type":"object","required":["instanceId","deleted"],"properties":{"instanceId":id,"deleted":{"type":"boolean"}}});
    let image = json!({"type":"object","required":["id","tags"],"properties":{"id":{"type":"string"},"tags":{"type":"array","items":{"type":"string"}}}});
    [
        ("instance.list", schema(&[], json!({})), json!({"type":"object","required":["instances"],"properties":{"instances":{"type":"array","items":instance}}})),
        ("instance.get", picked.clone(), instance.clone()),
        ("instance.save", schema(&["name","config"], json!({"instanceId":id,"name":{"type":"string","minLength":1},"config":config})), instance.clone()),
        ("instance.delete", picked.clone(), deleted.clone()),
        ("instance.start", picked, instance.clone()),
        ("instance.stop", targeted.clone(), instance.clone()),
        ("instance.forceStop", targeted.clone(), schema(&["accepted"], json!({"accepted":{"const":true}}))),
        ("instance.restart", targeted.clone(), instance.clone()),
        ("instance.deleteKeepData", schema(&["instanceId"], json!({"instanceId":id})), deleted.clone()),
        ("instance.deleteOwned", schema(&["instanceId"], json!({"instanceId":id})), schema(&["instanceId","deleted","containerRemoved","journalDirectoriesRemoved"], json!({"instanceId":id,"deleted":{"const":true},"containerRemoved":{"type":"boolean"},"journalDirectoriesRemoved":{"type":"integer"}}))),
        (RESOURCE_GET_ACTION, targeted, sample),
        ("instance.operation", schema(&["taskId"], json!({"taskId":{"type":"string","minLength":1}})), json!({"type":"object","anyOf":[instance,deleted]})),
        ("image.list", schema(&[], json!({})), json!({"type":"object","required":["images"],"properties":{"images":{"type":"array","items":image}}})),
    ].into_iter().map(|(name,input,output)| Action { name: name.into(), input_schema: input.as_object().unwrap().clone(), output_schema: output.as_object().unwrap().clone() }).collect()
}
