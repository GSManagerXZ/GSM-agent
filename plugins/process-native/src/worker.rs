use crate::{
    PLUGIN_ID,
    activation::{self, Link},
    model::{Lifecycle, LifecycleInput},
    run_logs::LogConfig,
    service,
    wire::{Command, Fault},
};
use anyhow::{Context, Result, anyhow, ensure};
use gsm_plugin_sdk::{
    Action, Call, CallError, Hooks, Object, PluginConfig, StreamCode, StreamError, StreamMethod,
    TaskContext, serve_with_streams,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    path::PathBuf,
    sync::{Arc, OnceLock},
    time::Duration,
};

const SHORT: Duration = Duration::from_secs(2);
const TASK: Duration = Duration::from_secs(10);
const ASYNC: &[&str] = &["instance.start", "instance.stop", "instance.restart"];

pub async fn run() -> Result<()> {
    let path = std::env::var_os("GSM_NODE_STATE_DIRECTORY")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .context("宿主未提供节点状态目录")?;
    let link = Arc::new(OnceLock::new());
    let start = link.clone();
    let reload = link.clone();
    let config = PluginConfig::new(LogConfig::default());
    let initial = config.clone();
    let hooks = Hooks::default()
        .on_start(move || async move {
            let connection = activation::start(&path).await?;
            apply(&connection, *initial.current()).await?;
            start
                .set(connection)
                .map_err(|_| anyhow!("原生 Runner 已绑定"))
        })
        .with_config_reload(
            config,
            |cfg| Ok(cfg.validate()?),
            move |_, new| {
                let reload = reload.clone();
                async move { apply(reload.get().context("原生 Runner 尚未绑定")?, *new).await }
            },
        );
    let stream_link = link.clone();
    serve_with_streams(
        PLUGIN_ID,
        env!("CARGO_PKG_VERSION"),
        declarations(),
        ASYNC.iter().map(|name| (*name).into()).collect(),
        vec![StreamMethod::TerminalAttach],
        move |call, task| {
            let link = link.clone();
            async move {
                invoke(
                    link.get()
                        .ok_or_else(|| Fault::unavailable("原生 Runner 尚未绑定"))?,
                    call,
                    task,
                )
                .await
            }
        },
        move |_, payload, peer| {
            let stream_link = stream_link.clone();
            async move {
                let link = stream_link.get().cloned().ok_or_else(|| StreamError {
                    code: StreamCode::Unavailable,
                    message: "原生 Runner 尚未绑定".into(),
                })?;
                crate::terminal::serve(link, payload, peer).await
            }
        },
        hooks,
    )
    .await
}

async fn apply(link: &Link, config: LogConfig) -> Result<()> {
    tokio::time::timeout(Duration::from_millis(2700), apply_checked(link, config))
        .await
        .context("配置下发时限内未收到确定的生效值")?
}

async fn apply_checked(link: &Link, config: LogConfig) -> Result<()> {
    let deadline = Duration::from_millis(750);
    let response = match link
        .request(Command::ApplyConfig { config }, deadline)
        .await
    {
        Ok(Ok(value)) => value,
        Ok(Err(error)) => return Err(anyhow!(error.message)),
        Err(error) if error.after_dispatch => {
            match link.request(Command::LogConfig, deadline).await {
                Ok(Ok(value)) => value,
                Ok(Err(error)) => return Err(anyhow!(error.message)),
                Err(error) => {
                    return Err(error.source).context("重载结果未知，不能确认 Runner 生效配额");
                }
            }
        }
        Err(error) => return Err(error.source).context("没有向原生 Runner 派发配额"),
    };
    let applied: LogConfig = serde_json::from_value(response)?;
    ensure!(applied == config, "Runner 未确认应用候选日志配额");
    Ok(())
}

async fn invoke(link: &Link, call: Call, task: TaskContext) -> Result<Object, CallError> {
    let action = call.action;
    let input = Value::Object(call.input);
    let is_task = ASYNC.contains(&action.as_str());
    if is_task != task.task_id.is_some() {
        return Err(CallError::invalid("生命周期操作必须走宿主持久任务"));
    }
    let result = match link
        .request(
            Command::Invoke {
                action: action.clone(),
                input: input.clone(),
                task_id: task.task_id.clone(),
            },
            if is_task { TASK } else { SHORT },
        )
        .await
    {
        Ok(answer) => answer,
        Err(error) if is_task && error.after_dispatch => {
            let task_id = task.task_id.expect("生命周期任务已核验");
            let kind = match action.as_str() {
                "instance.start" => Lifecycle::Start,
                "instance.stop" => Lifecycle::Stop,
                _ => Lifecycle::Restart,
            };
            let checked: LifecycleInput = serde_json::from_value(input)
                .map_err(|error| CallError::invalid(error.to_string()))?;
            let fingerprint = hex::encode(Sha256::digest(
                serde_json::to_vec(&(kind, checked)).map_err(Fault::internal)?,
            ));
            match link
                .request(
                    Command::FindOperation {
                        task_id: task_id.clone(),
                        fingerprint,
                    },
                    SHORT,
                )
                .await
            {
                Ok(answer) => answer,
                Err(_) => Err(Fault::unknown(format!(
                    "任务已派发但结果未确认；请查询原任务 {task_id}，不要重新提交"
                ))),
            }
        }
        Err(_)
            if matches!(
                action.as_str(),
                "instance.list" | "instance.get" | "instance.logs" | "instance.operation"
            ) =>
        {
            let path = link.state.clone();
            tokio::task::spawn_blocking(move || service::fallback(&path, &action, input))
                .await
                .map_err(Fault::internal)?
        }
        Err(error) if error.after_dispatch => Err(Fault::unknown(format!(
            "请求已派发但操作结果未确认：{}",
            error.source
        ))),
        Err(error) => Err(Fault::unavailable(format!(
            "无法连接原生 Runner：{}",
            error.source
        ))),
    }?;
    result
        .as_object()
        .cloned()
        .ok_or_else(|| Fault::internal("Runner 回执不是对象").into())
}

fn declarations() -> Vec<Action> {
    let id = json!({"type":"string","format":"uuid"});
    let picked = schema(&["instanceId"], json!({"instanceId":id}));
    let targeted = schema(
        &["instanceId", "runId"],
        json!({"instanceId":id,"runId":id}),
    );
    let config = schema(
        &["mode", "program", "args"],
        json!({"mode":{"enum":["native","pty"]},"program":{"type":"string","minLength":1},"args":{"type":"array","items":{"type":"string"}},"cwd":{"type":"string"},"recordLogs":{"type":"boolean","default":true},"cols":{"type":"integer","minimum":1,"maximum":gsm_pty_runtime::MAX_COLS},"rows":{"type":"integer","minimum":1,"maximum":gsm_pty_runtime::MAX_ROWS}}),
    );
    let run = json!({"type":"object","required":["runId","mode","state","recordLogs"],"properties":{"runId":id,"mode":{"enum":["native","pty"]},"state":{"enum":["starting","running","stopping","stopped","exited","unknown"]},"recordLogs":{"type":"boolean"}}});
    let instance = json!({"type":"object","required":["instanceId","name","config","revision","state"],"properties":{"instanceId":id,"name":{"type":"string"},"config":config,"revision":{"type":"integer"},"state":{"enum":["starting","running","stopping","stopped","exited","unknown"]},"run":run}});
    let specs = [
        (
            "instance.list",
            schema(&[], json!({})),
            json!({"type":"object","required":["instances"],"properties":{"instances":{"type":"array","items":instance}}}),
        ),
        ("instance.get", picked.clone(), instance.clone()),
        (
            "instance.save",
            schema(
                &["name", "config"],
                json!({"instanceId":id,"name":{"type":"string","minLength":1},"config":config}),
            ),
            instance.clone(),
        ),
        (
            "instance.delete",
            picked.clone(),
            json!({"type":"object","required":["deleted","instanceId"],"properties":{"deleted":{"type":"boolean"},"instanceId":id}}),
        ),
        ("instance.start", picked, instance.clone()),
        ("instance.stop", targeted.clone(), instance.clone()),
        ("instance.restart", targeted, instance.clone()),
        (
            "instance.logs",
            schema(
                &["instanceId"],
                json!({"instanceId":id,"runId":id,"afterSeq":{"type":"string","pattern":"^[0-9]+$"},"limit":{"type":"integer","minimum":1,"maximum":262144}}),
            ),
            json!({"type":"object","properties":{"runs":{"type":"array","items":run},"chunks":{"type":"array"}}}),
        ),
        (
            "instance.operation",
            schema(
                &["taskId"],
                json!({"taskId":{"type":"string","minLength":1}}),
            ),
            instance,
        ),
    ];
    specs
        .into_iter()
        .map(|(name, input, output)| Action {
            name: name.into(),
            input_schema: input.as_object().unwrap().clone(),
            output_schema: output.as_object().unwrap().clone(),
        })
        .collect()
}
fn schema(required: &[&str], properties: Value) -> Value {
    json!({"type":"object","additionalProperties":false,"required":required,"properties":properties})
}
