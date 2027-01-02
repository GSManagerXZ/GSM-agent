use crate::{
    PLUGIN_ID,
    activation::{self, Link},
    model::{Lifecycle, LifecycleInput, Save, SendCommandInput},
    resource,
    run_logs::LogConfig,
    service,
    wire::{Command, Fault},
};
use anyhow::{Context, Result, anyhow, ensure};
use gsm_plugin_sdk::{
    Action, BridgeCapability, BridgeError, Call, CallError, Hooks, Object, PluginConfig,
    StreamCode, StreamError, StreamMethod, TaskContext, resource::RESOURCE_GET_ACTION,
    serve_with_streams,
};
use gsm_steam_maintenance::protocol::{MAINTENANCE, MAINTENANCE_OPERATIONS, VERSION};
use serde_json::{Value, json};
use std::{
    path::PathBuf,
    sync::{Arc, RwLock},
    time::Duration,
};

const SHORT: Duration = Duration::from_secs(2);
const TASK: Duration = Duration::from_secs(10);
const ASYNC: &[&str] = &[
    "instance.start",
    "instance.stop",
    "instance.restart",
    "instance.stopGracefully",
    "instance.kill",
    "instance.sendCommand",
    "instance.purgeLocalData",
];

pub async fn run() -> Result<()> {
    let path = std::env::var_os("GSM_NODE_STATE_DIRECTORY")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .context("宿主未提供节点状态目录")?;
    let link = Arc::new(RwLock::new(None::<Link>));
    let start = link.clone();
    let reload = link.clone();
    let reload_path = path.clone();
    let config = PluginConfig::new(LogConfig::default());
    let initial = config.clone();
    let bridge_link = link.clone();
    let hooks = Hooks::default()
        .with_bridge_exports(
            vec![BridgeCapability {
                provider_id: PLUGIN_ID.into(),
                contract: MAINTENANCE.into(),
                version: VERSION,
                operations: MAINTENANCE_OPERATIONS
                    .iter()
                    .map(|operation| (*operation).into())
                    .collect(),
            }, BridgeCapability {
                provider_id: PLUGIN_ID.into(),
                contract: "gsm.jdk-guard".into(),
                version: 1,
                operations: vec!["jdkProbe".into(), "jdkRemove".into()],
            }],
            move |operation, input, mut stream| {
                let bridge_link = bridge_link.clone();
                async move {
                    if matches!(operation.as_str(), "jdkProbe" | "jdkRemove") {
                        let reply = jdk_bridge(&bridge_link, &operation, input).await?;
                        return stream.send_event(reply).await;
                    }
                    if operation != "check" {
                        return Err(BridgeError::new("invalidArgument", "未知 Steam 维护检查"));
                    }
                    let link = current(&bridge_link)
                        .map_err(|message| BridgeError::new("unavailable", message))?;
                    let reply = link
                        .request(
                            Command::Invoke {
                                action: "steam.maintenance.check".into(),
                                input: Value::Object(input),
                                task_id: None,
                            },
                            SHORT,
                        )
                        .await
                        .map_err(|_| {
                            BridgeError::new(
                                "unavailable",
                                "未确认原生 Runner 支持 Steam 维护，请排空旧 Runner 后重新加载",
                            )
                        })?
                        .map_err(|failure| BridgeError::new("unavailable", failure.message))?;
                    let Value::Object(reply) = reply else {
                        return Err(BridgeError::new("unavailable", "原生 Runner 回执无效"));
                    };
                    stream.send_event(reply).await
                }
            },
        )
        .with_cooperative_task_cancellation(["instance.sendCommand"])
        .on_start(move || async move {
            let connection = activation::start(&path).await?;
            apply(&connection, *initial.current()).await?;
            replace(&start, Some(connection.clone()))?;
            announce_boot(&connection).await;
            Ok(())
        })
        .with_config_reload(
            config,
            |cfg| Ok(cfg.validate()?),
            move |old, new| {
                let reload = reload.clone();
                let path = reload_path.clone();
                async move {
                    // 只请求 Runner 原子协作退役；活跃实例继续复用原所有者。
                    let deadline = tokio::time::Instant::now() + Duration::from_millis(2600);
                    let connection = tokio::time::timeout_at(deadline, activation::start(&path))
                        .await
                        .context("配置重载未在时限内确认原生 Runner")??;
                    rebind(
                        &reload,
                        connection,
                        *old,
                        *new,
                        deadline,
                        |link, config| async move { apply(&link, config).await },
                    )
                    .await
                }
            },
        );
    let stream_link = link.clone();
    serve_with_streams(
        PLUGIN_ID,
        env!("CARGO_PKG_VERSION"),
        declarations(),
        ASYNC.iter().map(|name| (*name).into()).collect(),
        vec![StreamMethod::TerminalAttach, StreamMethod::ResourceWatch],
        move |call, task| {
            let link = link.clone();
            async move {
                let connection = current(&link).map_err(Fault::unavailable)?;
                invoke(&connection, call, task).await
            }
        },
        move |method, payload, peer| {
            let stream_link = stream_link.clone();
            async move {
                let link = current(&stream_link).map_err(|message| StreamError {
                    code: StreamCode::Unavailable,
                    message: message.into(),
                })?;
                match method {
                    StreamMethod::TerminalAttach => {
                        crate::terminal::serve(link, payload, peer).await
                    }
                    StreamMethod::ResourceWatch => resource::serve(link, payload, peer).await,
                    _ => Err(StreamError {
                        code: StreamCode::InvalidArgument,
                        message: "原生插件不支持此流方法".into(),
                    }),
                }
            }
        },
        hooks,
    )
    .await
}

async fn jdk_bridge(
    binding: &RwLock<Option<Link>>,
    operation: &str,
    input: Object,
) -> Result<Object, BridgeError> {
    let unavailable = || BridgeError::new("jdkRejected", service::jdk::GUARD);
    let environment_id = match operation {
        "jdkProbe" if input.is_empty() => None,
        "jdkRemove" if input.len() == 1 => Some(
            input.get("environmentId").and_then(Value::as_str)
                .and_then(|s| uuid::Uuid::parse_str(s).ok()).filter(|id| !id.is_nil())
                .ok_or_else(|| BridgeError::new("invalidArgument", "缺少合法 JDK UUID"))?,
        ),
        _ => return Err(BridgeError::new("invalidArgument", "JDK 守卫操作或参数无效")),
    };
    let link = current(binding).map_err(|_| unavailable())?;
    if !link.jdk_guard {
        return Err(unavailable());
    }
    let unknown = || BridgeError::new("jdkUnknown", "未确认原 Runner 的卸载回执，不要重发");
    let answer = link.request(
        Command::JdkGuard { environment_id },
        if environment_id.is_some() { Duration::from_secs(120) } else { SHORT },
    ).await.map_err(|e| if environment_id.is_some() && e.after_dispatch { unknown() } else { unavailable() })?;
    match answer {
        Ok(Value::Object(value)) => Ok(value),
        Ok(_) => Err(unknown()),
        Err(fault) if matches!(fault.code, gsm_plugin_sdk::CallCode::OutcomeUnknown) => Err(unknown()),
        Err(fault) => Err(BridgeError::new("jdkRejected", fault.message)),
    }
}

const REBIND_ROLLBACK: Duration = Duration::from_millis(650);

fn current<T: Clone>(binding: &RwLock<Option<T>>) -> Result<T, &'static str> {
    binding
        .read()
        .map_err(|_| "原生 Runner 连接锁不可用")?
        .clone()
        .ok_or("原生 Runner 尚未确认绑定")
}

fn replace<T>(binding: &RwLock<Option<T>>, connection: Option<T>) -> Result<()> {
    *binding
        .write()
        .map_err(|_| anyhow!("原生 Runner 连接锁不可用"))? = connection;
    Ok(())
}

async fn rebind<T: Clone, F, Fut>(
    binding: &RwLock<Option<T>>,
    connection: T,
    old: LogConfig,
    new: LogConfig,
    deadline: tokio::time::Instant,
    apply: F,
) -> Result<()>
where
    F: Fn(T, LogConfig) -> Fut,
    Fut: Future<Output = Result<()>>,
{
    // 新动作不能使用尚未确认日志配置的连接；已开始的流仍持有原连接副本。
    replace(binding, None)?;
    if old == new {
        tokio::time::timeout_at(deadline, apply(connection.clone(), old)).await??;
        return replace(binding, Some(connection));
    }
    let candidate_deadline = deadline - REBIND_ROLLBACK;
    tokio::time::timeout_at(candidate_deadline, apply(connection.clone(), old))
        .await
        .context("原生 Runner 未及时确认已发布日志配置")??;
    let candidate = tokio::time::timeout_at(candidate_deadline, apply(connection.clone(), new))
        .await
        .context("原生 Runner 未及时确认候选日志配置")
        .and_then(|value| value);
    match candidate {
        Ok(()) => replace(binding, Some(connection)),
        Err(error) => {
            // 候选可能已提交但回执丢失；恢复旧值后才允许动作使用新连接。
            tokio::time::timeout_at(deadline, apply(connection.clone(), old))
                .await
                .context("候选配置失败，原生 Runner 未及时确认恢复旧配置")?
                .context("候选配置失败，且无法核实原生 Runner 的旧配置")?;
            replace(binding, Some(connection))?;
            Err(error)
        }
    }
}

#[cfg(test)]
mod rebind_tests {
    use super::*;
    use std::sync::Mutex;

    #[tokio::test]
    async fn unchanged_config_reconnects_and_keeps_existing_link_clones() {
        let binding = RwLock::new(Some(1));
        let existing_stream = current(&binding).unwrap();
        let config = LogConfig::default();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
        rebind(&binding, 2, config, config, deadline, |owner, applied| {
            assert_eq!(owner, 2);
            assert_eq!(applied, config);
            assert!(current(&binding).is_err());
            std::future::ready(Ok(()))
        })
        .await
        .unwrap();
        assert_eq!(current(&binding).unwrap(), 2);
        assert_eq!(existing_stream, 1);
    }

    #[tokio::test]
    async fn failed_candidate_restores_old_config_before_binding_new_owner() {
        let binding = RwLock::new(Some(1));
        let old = LogConfig::default();
        let new = LogConfig {
            instance_log_limit_mib: 0,
            ..old
        };
        assert_ne!(old, new);
        let attempts = Mutex::new(Vec::new());
        let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
        let failure = rebind(&binding, 2, old, new, deadline, |owner, config| {
            assert!(current(&binding).is_err());
            attempts.lock().unwrap().push((owner, config));
            std::future::ready(if config == new {
                Err(anyhow!("候选失败"))
            } else {
                Ok(())
            })
        })
        .await
        .unwrap_err();
        assert_eq!(failure.to_string(), "候选失败");
        assert_eq!(
            attempts.into_inner().unwrap(),
            [(2, old), (2, new), (2, old)]
        );
        assert_eq!(current(&binding).unwrap(), 2);
    }

    #[tokio::test]
    async fn unconfirmed_rollback_does_not_publish_the_connection() {
        let binding = RwLock::new(Some(1));
        let old = LogConfig::default();
        let new = LogConfig {
            instance_log_limit_mib: 0,
            ..old
        };
        let attempts = std::sync::atomic::AtomicUsize::new(0);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
        assert!(
            rebind(&binding, 2, old, new, deadline, |_, _| {
                let first = attempts.fetch_add(1, std::sync::atomic::Ordering::Relaxed) == 0;
                std::future::ready(if first {
                    Ok(())
                } else {
                    Err(anyhow!("应用失败"))
                })
            })
            .await
            .is_err()
        );
        assert!(current(&binding).is_err());
    }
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

/// Agent 每次启动上报自己的 boot_id，由 Runner 对同一标识只触发一轮自启动。
async fn announce_boot(link: &Link) {
    // 容器由独立入口在整批就绪后通知一次，Agent/Worker 换代不能重复触发自启。
    if std::env::var("GSM_CONTAINER_ACTIVATION").as_deref() == Ok("1") {
        return;
    }
    let Some(boot_id) = std::env::var("GSM_AGENT_BOOT_ID")
        .ok()
        .filter(|boot_id| !boot_id.is_empty())
    else {
        return;
    };
    if !link.event_policy {
        return;
    }
    let reported = match link.request(Command::AgentBoot { boot_id }, SHORT).await {
        Ok(Ok(_)) => Ok(()),
        Ok(Err(fault)) => Err(fault.message),
        Err(error) => Err(error.source.to_string()),
    };
    if let Err(message) = reported {
        eprintln!("WARN process-native 上报 Agent 启动标识未成功，本轮不自动启动：{message}");
    }
}

fn check_java_support(supported: bool, action: &str, input: &Value) -> Result<(), Fault> {
    if !supported
        && (action == "instance.environmentCheck"
            || (action == "instance.save" && input.pointer("/config/environmentId").is_some()))
    {
        return Err(Fault::unavailable(
            "原 Runner 不支持 JDK 绑定，未保存或停止实例；请排空运行后重载原生插件",
        ));
    }
    Ok(())
}

#[test]
fn old_runner_rejects_binding_but_keeps_legacy_save() {
    let input = json!({"config":{"environmentId":uuid::Uuid::new_v4()}});
    assert!(check_java_support(false, "instance.save", &input).is_err());
    assert!(check_java_support(true, "instance.save", &input).is_ok());
    assert!(check_java_support(false, "instance.save", &json!({"config":{}})).is_ok());
}

fn runner_command(
    action: &str,
    input: Value,
    task_id: Option<String>,
    request_id: String,
) -> Command {
    if action == "instance.save" && input.get("instanceId").is_some_and(Value::is_string) {
        Command::Edit { request_id, input }
    } else {
        Command::Invoke {
            action: action.into(),
            input,
            task_id,
        }
    }
}

async fn invoke(link: &Link, call: Call, task: TaskContext) -> Result<Object, CallError> {
    let action = call.action;
    let mut input = Value::Object(call.input);
    let is_task = ASYNC.contains(&action.as_str());
    if is_task != task.task_id.is_some() {
        return Err(CallError::invalid("生命周期操作必须走宿主持久任务"));
    }
    if action == "instance.controlCapabilities" {
        if input.as_object().is_none_or(|v| !v.is_empty()) {
            return Err(CallError::invalid("控制能力查询不接受参数"));
        }
        return as_object(
            json!({"gracefulStop":link.stop_control,"forceStop":link.stop_control,"stopOnStdinEof":link.stop_control && cfg!(windows),"eventPolicy":link.event_policy,"kill":link.scheduled_control,"managedStdin":link.scheduled_control,"cpuCores":link.cpu_cores,"javaHome":link.java_home,"storageQuotaVersion":link.storage_quota_version}),
        );
    }
    check_java_support(link.java_home, &action, &input)?;
    if action == "instance.save"
        && !link.cpu_cores
        && let Some(cores) = input.pointer("/config/cpuCores")
    {
        if !cores.as_array().is_some_and(Vec::is_empty) {
            return Err(Fault::unavailable(
                "现有原生 Runner 不支持 CPU 绑定；请排空原运行并重载插件后重试，未保存实例",
            )
            .into());
        }
        input["config"]
            .as_object_mut()
            .expect("已核实配置")
            .remove("cpuCores");
    }
    if !link.scheduled_control {
        if matches!(action.as_str(), "instance.kill" | "instance.sendCommand")
            || input
                .pointer("/config/managedStdin")
                .and_then(Value::as_bool)
                == Some(true)
        {
            return Err(Fault::unavailable(
                "现有原生 Runner 不支持直接终止或受管 stdin；排空后重新加载插件，再启动实例",
            )
            .into());
        }
        if action == "instance.save"
            && input
                .pointer("/config/managedStdin")
                .and_then(Value::as_bool)
                == Some(false)
        {
            input["config"]
                .as_object_mut()
                .expect("已核实配置")
                .remove("managedStdin");
        }
    }
    if action == "instance.sendCommand" {
        return send_command(link, input, task).await;
    }
    if matches!(
        action.as_str(),
        "instance.events.get" | "instance.events.save"
    ) {
        if !link.event_policy {
            return Err(
                Fault::unavailable("现有原生 Runner 不支持事件策略；排空后重新加载插件").into(),
            );
        }
        if action == "instance.events.save" {
            input = events_save_input(input)?;
        }
    }
    if !link.stop_control
        && (matches!(
            action.as_str(),
            "instance.stopGracefully" | "instance.forceStop" | "instance.purgeLocalData"
        ) || input.pointer("/config/stopOnStdinEof").is_some())
    {
        return Err(
            Fault::unavailable("现有原生 Runner 不支持此停止能力；排空后重新加载插件").into(),
        );
    }
    if action == RESOURCE_GET_ACTION {
        let query =
            serde_json::from_value(input).map_err(|error| Fault::invalid(error.to_string()))?;
        return as_object(
            serde_json::to_value(resource::sample(link, query).await?).map_err(Fault::internal)?,
        );
    }
    if action == "instance.save"
        && input.get("createId").is_none()
        && !link.supports_resources()
        && input
            .get("config")
            .is_some_and(|cfg| cfg.get("limits").is_some())
    {
        let save: Save =
            serde_json::from_value(input).map_err(|error| Fault::invalid(error.to_string()))?;
        save.config.validate_limits().map_err(Fault::invalid)?;
        if !save.config.limits.is_empty() {
            return Err(
                Fault::unavailable("现有原生 Runner 未协商限额能力；排空后重新加载插件").into(),
            );
        }
        // 旧 Runner 的 Config 拒绝未知字段；显式空限额与原配置完全等价。
        input = serde_json::to_value(save).map_err(Fault::internal)?;
    }
    let resolution = (action == "instance.resolveSave")
        .then(|| service::ResolveSave::parse(input.clone()))
        .transpose()?;
    let result = match link
        .request(
            runner_command(&action, input.clone(), task.task_id.clone(), call.request_id),
            if action == "instance.purgeLocalData" {
                Duration::from_secs(65)
            } else if is_task {
                TASK
            } else {
                SHORT
            },
        )
        .await
    {
        Ok(answer) => answer,
        Err(error) if is_task && action != "instance.purgeLocalData" && error.after_dispatch => {
            let task_id = task.task_id.expect("生命周期任务已核验");
            let kind = match action.as_str() {
                "instance.start" => Lifecycle::Start,
                "instance.stop" => Lifecycle::Stop,
                "instance.stopGracefully" => Lifecycle::StopGracefully,
                "instance.kill" => Lifecycle::Kill,
                _ => Lifecycle::Restart,
            };
            let checked: LifecycleInput = serde_json::from_value(input)
                .map_err(|error| CallError::invalid(error.to_string()))?;
            let fingerprint = service::fingerprint(&(kind, checked))?;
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
        Err(error) if resolution.is_some() => Err(Fault::unavailable(format!(
            "未向原生 Runner 派发保存核对：{}",
            error.source
        ))),
        Err(error) => Err(Fault::unavailable(format!(
            "无法连接原生 Runner：{}",
            error.source
        ))),
    }?;
    if resolution.is_some_and(|request| request.receipt() != result) {
        return Err(Fault::unknown("原生 Runner 保存核对回执不匹配，请按原号重新核对").into());
    }
    as_object(result)
}

async fn send_command(link: &Link, input: Value, task: TaskContext) -> Result<Object, CallError> {
    let input: SendCommandInput =
        serde_json::from_value(input).map_err(|error| CallError::invalid(error.to_string()))?;
    input.line()?;
    if task.is_cancellation_requested() {
        return Err(task.complete_cancelled());
    }
    let task_id = task.task_id.clone().expect("已核对宿主持久任务");
    let fingerprint = service::fingerprint(&("instance.sendCommand", &input))?;
    let reply = match link
        .request_with_cancel(
            Command::WriteStdin {
                task_id: task_id.clone(),
                input,
            },
            TASK,
            task.cancelled(),
        )
        .await
    {
        Ok(answer) => answer,
        Err(error) if !error.after_dispatch => {
            return Err(
                Fault::unavailable(format!("未向原生 Runner 派发命令：{}", error.source)).into(),
            );
        }
        Err(_) => match link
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
                "原输入任务 {task_id} 的回执未确认，不要重新发送"
            ))),
        },
    }?;
    if reply.get("cancelled").and_then(Value::as_bool) == Some(true) {
        return Err(task.complete_cancelled());
    }
    as_object(reply)
}

fn events_save_input(mut input: Value) -> Result<Value, Fault> {
    // Struct 数字全是浮点；发给原生 Runner 的四个事件策略数值仍用整数。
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

#[cfg(test)]
#[test]
fn save_resolution_is_sync_and_only_edits_forward_call_identity() {
    let action = declarations()
        .into_iter()
        .find(|a| a.name == "instance.resolveSave")
        .unwrap();
    assert!(!ASYNC.contains(&action.name.as_str()));
    assert_eq!(
        action.input_schema["required"],
        json!(["instanceId", "saveRequestId", "revision"])
    );
    assert_eq!(action.output_schema["properties"]["unchanged"]["const"], true);
    assert_eq!(action.output_schema["additionalProperties"], false);
    let id = uuid::Uuid::new_v4();
    let key = uuid::Uuid::new_v4().to_string();
    let command = |input| runner_command("instance.save", input, None, key.clone());
    assert!(matches!(
        command(json!({"instanceId":id})), Command::Edit { request_id, .. } if request_id == key
    ));
    assert!(matches!(command(json!({"createId":id})), Command::Invoke { .. }));
    assert!(matches!(command(json!({})), Command::Invoke { .. }));
}

#[cfg(test)]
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

#[cfg(test)]
#[tokio::test]
async fn event_save_decoder_forwards_only_exact_integers_to_runner() {
    use gsm_plugin_sdk::{HostFrame, read_frame, write_frame};

    async fn decode(input: Value) -> Result<Value, Fault> {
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
        events_save_input(Value::Object(input))
    }

    let mut input = json!({"events":{
        "crashRestart":{"delaySeconds":3.0,"maxRetries":3.0,"stableWindowSeconds":60.0},
        "autoStart":{"delaySeconds":0.0}
    }});
    let integer = json!({"events":{"crashRestart":{"delaySeconds":3,"maxRetries":3,
        "stableWindowSeconds":60},"autoStart":{"delaySeconds":0}}});
    assert_eq!(decode(input.clone()).await.unwrap(), integer);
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
    assert_eq!(decode(integer.clone()).await.unwrap(), integer);
}

fn as_object(result: Value) -> Result<Object, CallError> {
    result
        .as_object()
        .cloned()
        .ok_or_else(|| Fault::internal("Runner 回执不是对象").into())
}

#[cfg(test)]
#[test]
fn cpu_cores_schema_and_pty_stop_bytes() {
    let actions = declarations();
    let save = actions.iter().find(|a| a.name == "instance.save").unwrap();
    let schema = &save.input_schema["properties"]["config"]["properties"]["cpuCores"];
    assert_eq!(schema["items"]["maximum"], crate::model::MAX_CORE);
    assert_eq!(schema["uniqueItems"], true);
    let input: LifecycleInput = serde_json::from_value(
        json!({"instanceId":uuid::Uuid::new_v4(),"runId":uuid::Uuid::new_v4(),"stopInput":"\u{3}"}),
    )
    .unwrap();
    let decoded: LifecycleInput =
        serde_json::from_slice(&serde_json::to_vec(&input).unwrap()).unwrap();
    assert_eq!(decoded.stop_input.unwrap().as_bytes(), &[3]);
}

fn declarations() -> Vec<Action> {
    let id = json!({"type":"string","format":"uuid"});
    let picked = schema(&["instanceId"], json!({"instanceId":id}));
    let targeted = schema(
        &["instanceId", "runId"],
        json!({"instanceId":id,"runId":id}),
    );
    let decimal = json!({"type":"string","pattern":"^[0-9]{1,20}$"});
    let limits = schema(
        &[],
        json!({"cpuMillicores":{"type":"integer","minimum":1,"maximum":u32::MAX},"memoryBytes":decimal,"taskLimit":{"type":"integer","minimum":1,"maximum":u32::MAX}}),
    );
    let config = schema(
        &["mode", "program", "args"],
        json!({"mode":{"enum":["native","pty"]},"program":{"type":"string","minLength":1},"args":{"type":"array","items":{"type":"string"}},"cwd":{"type":"string"},"recordLogs":{"type":"boolean","default":true},"cols":{"type":"integer","minimum":1,"maximum":gsm_pty_runtime::MAX_COLS},"rows":{"type":"integer","minimum":1,"maximum":gsm_pty_runtime::MAX_ROWS},"limits":limits,"environmentId":{"oneOf":[id,{"type":"null"}],"description":"本节点 JDK；省略保留，null 清除"},"cpuCores":crate::model::cpu::schema(crate::model::MAX_CORE),"stopOnStdinEof":{"type":"boolean","default":false},"managedStdin":{"type":"boolean","default":false}}),
    );
    let sample = schema(
        &["sampledAtUnixMs"],
        json!({"sampledAtUnixMs":decimal,"cpuPercent":{"type":"number","minimum":0},"memoryBytes":decimal,"memoryKind":{"type":"string"},"taskCount":decimal,"taskKind":{"type":"string"},"rxBytes":decimal,"txBytes":decimal,"readBytes":decimal,"writeBytes":decimal,"limits":limits}),
    );
    let run = json!({"type":"object","required":["runId","mode","state","recordLogs"],"properties":{"runId":id,"mode":{"enum":["native","pty"]},"state":{"enum":["starting","running","stopping","stopped","exited","unknown"]},"recordLogs":{"type":"boolean"},"managedStdin":{"type":"boolean","default":false}}});
    let instance = json!({"type":"object","required":["instanceId","name","config","revision","state"],"properties":{"instanceId":id,"name":{"type":"string"},"config":config,"revision":{"type":"integer"},"state":{"enum":["starting","running","stopping","stopped","exited","unknown"]},"run":run,"stopMode":{"enum":["exited","forced"]}}});
    let delivery = schema(
        &["instanceId", "runId", "delivery", "bytesWritten"],
        json!({"instanceId":id,"runId":id,"delivery":{"enum":["written","not_written","partial"]},"bytesWritten":{"type":"integer","minimum":0,"maximum":4096},"reason":{"type":"string"},"cancelled":{"const":true}}),
    );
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
    let mut save_input = schema(
        &["name", "config"],
        json!({"instanceId":id,"createId":{"type":"string","format":"uuid","not":{"const":"00000000-0000-0000-0000-000000000000"},"description":"仅创建：指定未使用的非全零实例 ID，不可与 instanceId 同传。"},"name":{"type":"string","minLength":1},"config":config}),
    );
    save_input["not"] = json!({"required":["instanceId","createId"]});
    let revision = json!({"type":"integer","minimum":1,"maximum":9_007_199_254_740_991_u64});
    let specs = [
        (
            "instance.list",
            schema(&[], json!({})),
            json!({"type":"object","required":["instances"],"properties":{"instances":{"type":"array","items":instance}}}),
        ),
        ("instance.get", picked.clone(), instance.clone()),
        (
            "instance.environmentCheck",
            picked.clone(),
            schema(
                &["instanceId", "revision", "ready", "environmentId"],
                json!({"instanceId":id,"revision":{"type":"integer"},"ready":{"type":"boolean"},"environmentId":{"oneOf":[id,{"type":"null"}]}}),
            ),
        ),
        ("instance.events.get", picked.clone(), event_view.clone()),
        (
            "instance.events.save",
            schema(
                &["instanceId", "events"],
                json!({"instanceId":id,"events":event_policy,"resetCircuit":{"type":"boolean","default":false}}),
            ),
            event_view,
        ),
        (RESOURCE_GET_ACTION, targeted.clone(), sample),
        ("instance.save", save_input, instance.clone()),
        (
            "instance.resolveSave",
            schema(
                &["instanceId", "saveRequestId", "revision"],
                json!({"instanceId":id,"saveRequestId":id,"revision":revision}),
            ),
            schema(
                &["instanceId", "saveRequestId", "revision", "unchanged"],
                json!({"instanceId":id,"saveRequestId":id,"revision":revision,"unchanged":{"type":"boolean","const":true}}),
            ),
        ),
        (
            "instance.delete",
            picked.clone(),
            json!({"type":"object","required":["deleted","instanceId"],"properties":{"deleted":{"type":"boolean"},"instanceId":id}}),
        ),
        (
            "instance.purgeLocalData",
            picked.clone(),
            schema(
                &["instanceId", "logFilesRemoved"],
                json!({"instanceId":id,"logFilesRemoved":{"type":"integer"}}),
            ),
        ),
        ("instance.start", picked, instance.clone()),
        ("instance.stop", targeted.clone(), instance.clone()),
        ("instance.kill", targeted.clone(), instance.clone()),
        (
            "instance.sendCommand",
            schema(
                &["instanceId", "runId", "text"],
                json!({"instanceId":id,"runId":id,"text":{"type":"string","minLength":1,"maxLength":4095}}),
            ),
            delivery.clone(),
        ),
        (
            "instance.stopGracefully",
            schema(
                &["instanceId", "runId"],
                json!({"instanceId":id,"runId":id,"stopInput":{"type":"string","maxLength":4096,"description":"仅原生 PTY，按 UTF-8 原样发送；Ctrl+C 传单字节 0x03，不附加回车。"}}),
            ),
            instance.clone(),
        ),
        (
            "instance.forceStop",
            targeted.clone(),
            schema(&["accepted"], json!({"accepted":{"const":true}})),
        ),
        (
            "instance.controlCapabilities",
            schema(&[], json!({})),
            schema(
                &[
                    "gracefulStop",
                    "forceStop",
                    "stopOnStdinEof",
                    "kill",
                    "managedStdin",
                ],
                json!({"gracefulStop":{"type":"boolean"},"forceStop":{"type":"boolean"},"stopOnStdinEof":{"type":"boolean"},"eventPolicy":{"type":"boolean"},"kill":{"type":"boolean"},"managedStdin":{"type":"boolean"},"cpuCores":{"type":"boolean"},"javaHome":{"type":"boolean"},"storageQuotaVersion":{"type":"integer"}}),
            ),
        ),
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
            json!({"type":"object","anyOf":[instance,delivery]}),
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
