use crate::{
    accounts::{BoundLogin, LoginChoice},
    challenge::{Rejected, Secret},
    config::{Config, Environment},
    drive::error,
    service::{self, AuthRequest, BranchQuery, Game, Result, Service, unavailable},
};
use gsm_plugin_sdk::{
    Action, Call, CallCode, CallError, Hooks, Object, TaskContext, TaskErrorCode, serve_with_tasks,
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use std::{path::PathBuf, sync::Arc};
use uuid::Uuid;

const ID: &str = "steam.deployment";
const PROBE: &str = "environment.probe";
const INSTALL: &str = "environment.install";
const AUTH: &str = "auth.run";
const DELETE: &str = "accounts.delete";
const DEPLOY: &str = "deployment.run";
const BRANCHES: &str = "branches.list";
const TASKS: &[&str] = &[
    PROBE,
    INSTALL,
    AUTH,
    DELETE,
    DEPLOY,
    BRANCHES,
    #[cfg(target_os = "linux")]
    "operation.reconcile",
];
// 需要中途停机的长操作；其余任务本身很短。
const COOPERATIVE: &[&str] = &[PROBE, AUTH, DEPLOY, BRANCHES, INSTALL];

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct AccountRef {
    account_id: Uuid,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct TaskRef {
    task_id: Uuid,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ReplyRef {
    task_id: Uuid,
    account_id: Uuid,
    challenge_id: Uuid,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct PublicDeployment {
    environment: Environment,
    game: Game,
    #[serde(default)]
    login: LoginChoice,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct BoundDeployment {
    environment: Environment,
    game: Game,
    login: BoundLogin,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Empty {}

pub async fn run() -> anyhow::Result<()> {
    let state = std::env::var_os("GSM_NODE_STATE_DIRECTORY")
        .filter(|value| !value.is_empty())
        .ok_or_else(|| anyhow::anyhow!("Agent 未提供节点状态目录"))?;
    let config = gsm_plugin_sdk::PluginConfig::new(Config::default());
    let service = Arc::new(Service::open(PathBuf::from(state), config.clone())?);
    serve_with_tasks(
        ID,
        env!("CARGO_PKG_VERSION"),
        actions(),
        TASKS.iter().map(|action| (*action).into()).collect(),
        move |call, context| {
            let service = service.clone();
            async move { handler(&service, call, context).await }
        },
        Hooks::default()
            .with_config_reload(config, Config::validate, |_, _| async { Ok(()) })
            .with_bridge_imports(service::imports())
            .with_cooperative_task_cancellation(COOPERATIVE.iter().copied()),
    )
    .await
}

async fn handler(service: &Service, call: Call, context: TaskContext) -> Result<Object> {
    if context.is_running_task() != TASKS.contains(&call.action.as_str()) {
        return Err(CallError::invalid("Steam 长操作只能通过任务执行"));
    }
    // 任务快照不含输入。先落盘再启动；崩溃或结果未知时不能凭 Docker 无容器释放宿主占用。
    #[cfg(target_os = "linux")]
    if matches!(call.action.as_str(), PROBE | AUTH | DEPLOY | BRANCHES)
        && call
            .input
            .get("environment")
            .and_then(Value::as_object)
            .unwrap_or(&call.input)
            .get("runtime")
            .and_then(Value::as_str)
            == Some("native")
    {
        let task = service::task_id(&context)?;
        service.storage.mark_native(task).map_err(unavailable)?;
        let result = execute(service, call, context).await;
        if !matches!(&result, Err(e) if matches!(e.code, CallCode::OutcomeUnknown)) {
            std::fs::remove_file(service.storage.native_marker(task)).map_err(|e| {
                error(
                    CallCode::OutcomeUnknown,
                    format!("原生 Steam 任务已结束但移除占用标记失败：{e}；请核对原任务，不要重发"),
                )
            })?;
        }
        return result;
    }
    execute(service, call, context).await
}

async fn execute(service: &Service, call: Call, context: TaskContext) -> Result<Object> {
    let mut input = call.input;
    let result = match call.action.as_str() {
        "environment.get" => service.preflight(decode(input)?, &context).await?,
        "environment.probe.submit" => {
            let environment: Environment = decode(input)?;
            return submit(&context, PROBE, call.request_id, &environment).await;
        }
        PROBE => service.probe(decode(input)?, &context).await?,
        "environment.install.submit" => {
            if decode::<Environment>(input.clone())?.runtime.docker() {
                return Err(CallError::invalid(
                    "Linux 安装宿主 SteamCMD 需要 runtime: native",
                ));
            }
            return submit(&context, INSTALL, call.request_id, &input).await;
        }
        INSTALL => service.install(decode(input)?, &context).await?,
        "branches.submit" => {
            return submit_branches(decode(input)?, &context, call.request_id.as_str()).await;
        }
        BRANCHES => service.run_branches(decode(input)?, &context).await?,
        "accounts.list" => {
            let _: Empty = decode(input)?;
            let accounts = service.storage.read().map_err(unavailable)?;
            json!({"activeAccountId":accounts.active(),"accounts":accounts.values().collect::<Vec<_>>()})
        }
        "accounts.active.set" => {
            let key: AccountRef = decode(input)?;
            service
                .storage
                .update(|accounts| {
                    accounts
                        .select(key.account_id)
                        .map_err(|_| anyhow::anyhow!("目标 Steam 账号不存在"))
                })
                .map_err(unavailable)?;
            json!({"activeAccountId":key.account_id})
        }
        "accounts.delete.submit" => {
            let key: AccountRef = decode(input)?;
            return submit(&context, DELETE, call.request_id, &key).await;
        }
        DELETE => {
            service
                .delete_account(decode::<AccountRef>(input)?.account_id, &context)
                .await?
        }
        "auth.begin" => {
            let request: AuthRequest = decode(input)?;
            if !crate::steamcmd::login_name(&request.login_name) {
                return Err(CallError::invalid("Steam 登录账号名无效"));
            }
            return submit(&context, AUTH, call.request_id, &request).await;
        }
        AUTH => service.auth(decode(input)?, &context).await?,
        "auth.status" => {
            let key: TaskRef = decode(input)?;
            let status = context
                .tasks
                .get(key.task_id.to_string())
                .await
                .map_err(task_error)?;
            if status.action != AUTH {
                return Err(error(CallCode::NotFound, "原任务不是 Steam 认证"));
            }
            json!({"task":status,"interaction":service.broker.status(&key.task_id.to_string())})
        }
        "auth.respond" => {
            let secret = match input.remove("value") {
                Some(Value::String(value)) => Secret::new(value),
                _ => return Err(CallError::invalid("Steam 挑战应答必须是一行文本")),
            };
            let key: ReplyRef = decode(input)?;
            service
                .broker
                .respond(
                    &key.task_id.to_string(),
                    key.account_id,
                    key.challenge_id,
                    secret,
                )
                .map_err(|reason| {
                    let message = match reason {
                        Rejected::Expired => "Steam 挑战已过期；请查询原认证任务",
                        Rejected::NoInputExpected => {
                            "当前 Steam 挑战只能在官方手机应用确认，无需提供代码"
                        }
                        Rejected::InvalidSecret => "Steam 挑战应答为空、过长或包含终端控制字符",
                        _ => "此应答不属于当前 Steam 挑战，或本次挑战已经消费；不要重发",
                    };
                    CallError::invalid(message)
                })?;
            json!({"accepted":true})
        }
        "deployment.submit" => {
            let request: PublicDeployment = decode(input)?;
            request.game.validate_for(request.environment.runtime)?;
            let login = service.deployment_login(&request.game, request.login)?;
            let bound = BoundDeployment {
                environment: request.environment,
                game: request.game,
                login,
            };
            return submit(&context, DEPLOY, call.request_id, &bound).await;
        }
        DEPLOY => {
            let request: BoundDeployment = decode(input)?;
            service
                .deploy(request.environment, request.game, request.login, &context)
                .await?
        }
        #[cfg(target_os = "linux")]
        "operation.reconcile" => {
            service
                .reconcile(decode::<TaskRef>(input)?.task_id, &context)
                .await?
        }
        "operation.get" => {
            let request: TaskRef = decode(input)?;
            let snapshot = context
                .tasks
                .get(request.task_id.to_string())
                .await
                .map_err(task_error)?;
            json!({"task":snapshot})
        }
        _ => return Err(CallError::unknown_action()),
    };
    as_object(result)
}

fn decode<T: DeserializeOwned>(object: Object) -> Result<T> {
    serde_json::from_value(Value::Object(object))
        .map_err(|_| CallError::invalid("Steam 动作输入字段缺失、类型不符或包含未知字段"))
}

fn as_object(value: Value) -> Result<Object> {
    let Value::Object(object) = value else {
        return Err(error(CallCode::Internal, "Steam 动作回执格式不符"));
    };
    Ok(object)
}

fn task_error(failure: gsm_plugin_sdk::TaskError) -> CallError {
    let code = match failure.code {
        TaskErrorCode::InvalidArgument | TaskErrorCode::Conflict => CallCode::InvalidArgument,
        TaskErrorCode::NotFound => CallCode::NotFound,
        TaskErrorCode::ResourceExhausted => CallCode::ResourceExhausted,
        TaskErrorCode::FailedPrecondition | TaskErrorCode::Unavailable => CallCode::Unavailable,
        TaskErrorCode::Internal => CallCode::Internal,
    };
    error(code, failure.message)
}

/// 先校验参数再登记为宿主持久任务；受理不等于分支查询完成。
async fn submit_branches(
    query: BranchQuery,
    context: &TaskContext,
    request: &str,
) -> Result<Object> {
    query.app_id()?;
    submit(context, BRANCHES, request.to_owned(), &query).await
}

async fn submit(
    context: &TaskContext,
    action: &str,
    request: String,
    input: &impl Serialize,
) -> Result<Object> {
    let input = serde_json::to_value(input)
        .map_err(|_| error(CallCode::Internal, "Steam 任务参数序列化失败"))?;
    let snapshot = context
        .tasks
        .submit(action, request, as_object(input)?)
        .await
        .map_err(task_error)?;
    as_object(json!({"task":snapshot}))
}

fn actions() -> Vec<Action> {
    let id = json!({"type":"string","format":"uuid"});
    let mut environment = json!({"type":"object","properties":{"expectedSteamcmdConfigToken":{"type":"string","pattern":"^[0-9a-f]{64}$"}},"additionalProperties":false});
    if cfg!(target_os = "linux") {
        environment["properties"]["runtime"] = json!({"type":"string","enum":["native"]});
    } else {
        environment["properties"]["steamcmdDirectory"] = json!({"type":"string"});
    }
    let mut game = json!({"type":"object","properties":{
        "action":{"enum":["install","update","validate","reinstall"]},"appId":{"type":"string","pattern":"^[1-9][0-9]*$"},
        "directory":{"type":"string"},"instanceId":id,"revision":{"type":"string"},"confirmReinstall":{"type":"boolean"},
        "branch":{"type":"string","minLength":1,"maxLength":64}
    },"required":["action","appId","directory"],"additionalProperties":false});
    if cfg!(target_os = "linux") {
        game["properties"]["directoryLayout"] = json!({"type":"string","enum":["root"]});
    }
    let login = json!({"type":"object","properties":{"mode":{"enum":["anonymous","account","current"]},"accountId":id},"required":["mode"],"additionalProperties":false});
    let task = schema(json!({"taskId":id}), &["taskId"]);
    let account = schema(json!({"accountId":id}), &["accountId"]);
    let authentication = schema(
        json!({"environment":environment,"loginName":{"type":"string"},"accountId":id}),
        &["environment", "loginName"],
    );
    let target = schema(
        json!({"environment":environment,"game":game,"login":login}),
        &["environment", "game"],
    );
    let branches = schema(
        json!({"appId":{"type":"string","pattern":"^[1-9][0-9]*$"},"environment":environment.clone()}),
        &["appId"],
    );
    let response = schema(
        json!({"taskId":id,"accountId":id,"challengeId":id,"value":{"type":"string","writeOnly":true}}),
        &["taskId", "accountId", "challengeId", "value"],
    );
    [
        ("environment.get", environment.clone()),
        ("environment.install.submit", environment.clone()),
        (INSTALL, environment.clone()),
        ("environment.probe.submit", environment.clone()),
        (PROBE, environment),
        ("accounts.list", schema(json!({}), &[])),
        ("accounts.active.set", account.clone()),
        ("accounts.delete.submit", account.clone()),
        (DELETE, account),
        ("auth.begin", authentication.clone()),
        (AUTH, authentication),
        ("auth.status", task.clone()),
        ("auth.respond", response),
        ("deployment.submit", target.clone()),
        (DEPLOY, target),
        ("branches.submit", branches.clone()),
        (BRANCHES, branches),
        #[cfg(target_os = "linux")]
        ("operation.reconcile", task.clone()),
        ("operation.get", task),
    ]
    .into_iter()
    .map(|(name, input)| Action {
        name: name.into(),
        input_schema: input.as_object().cloned().unwrap_or_default(),
        output_schema: json!({"type":"object"})
            .as_object()
            .cloned()
            .unwrap_or_default(),
    })
    .collect()
}

fn schema(properties: Value, required: &[&str]) -> Value {
    json!({"type":"object","properties":properties,"required":required,"additionalProperties":false})
}

#[cfg(test)]
mod tests {
    use super::*;

    fn action(name: &str) -> Action {
        actions()
            .into_iter()
            .find(|action| action.name == name)
            .expect(name)
    }

    #[test]
    fn native_runtime_is_explicit_only_on_linux() {
        let environment = action("environment.get").input_schema;
        assert_eq!(
            action("environment.install.submit").input_schema,
            environment
        );
        assert!(TASKS.contains(&INSTALL) && COOPERATIVE.contains(&INSTALL));
        if cfg!(target_os = "linux") {
            assert_eq!(
                environment["properties"]["runtime"],
                json!({"type":"string","enum":["native"]})
            );
        } else {
            assert!(environment["properties"].get("runtime").is_none());
        }
        for value in [json!(null), json!(false), json!("docker"), json!("native")] {
            assert_eq!(
                decode::<Environment>(object(json!({"runtime":value}))).is_ok(),
                cfg!(target_os = "linux") && value == "native"
            );
        }
        assert!(json!(Environment::default()).get("runtime").is_none());
    }

    #[test]
    fn branch_listing_is_a_cancellable_task_with_an_optional_environment() {
        for name in ["branches.submit", BRANCHES] {
            let schema = action(name).input_schema;
            assert_eq!(schema["additionalProperties"], json!(false));
            assert_eq!(schema["required"], json!(["appId"]));
            assert_eq!(
                schema["properties"]["appId"],
                json!({"type":"string","pattern":"^[1-9][0-9]*$"})
            );
            assert_eq!(
                schema["properties"]["environment"],
                Value::Object(action("environment.probe.submit").input_schema)
            );
            assert_eq!(schema["properties"].as_object().unwrap().len(), 2);
        }
        assert!(TASKS.contains(&BRANCHES));
        assert!(COOPERATIVE.contains(&BRANCHES));
        for name in COOPERATIVE {
            assert!(TASKS.contains(name), "{name} 必须先是宿主持久任务");
        }
        assert_eq!(
            actions()
                .into_iter()
                .map(|action| action.name)
                .filter(|name| name == BRANCHES)
                .count(),
            1
        );
    }

    #[test]
    fn deployment_game_accepts_an_optional_bounded_branch() {
        for name in ["deployment.submit", DEPLOY] {
            let game = &action(name).input_schema["properties"]["game"];
            assert_eq!(
                game["properties"].get("directoryLayout").is_some(),
                cfg!(target_os = "linux")
            );
            assert_eq!(
                game["properties"]["branch"],
                json!({"type":"string","minLength":1,"maxLength":64})
            );
            assert_eq!(game["required"], json!(["action", "appId", "directory"]));
            assert_eq!(game["additionalProperties"], json!(false));
        }
    }

    #[test]
    fn branch_query_decodes_without_environment_and_rejects_unknown_fields() {
        let valid = |input: Value| {
            decode::<BranchQuery>(object(input)).is_ok_and(|query| {
                query.environment.steamcmd_directory.is_none()
                    && query
                        .app_id()
                        .is_ok_and(|app_id| app_id.to_string() == "896660")
            })
        };
        assert!(valid(json!({"appId":"896660"})));
        assert!(valid(json!({"appId":"896660","environment":{}})));
        for invalid in ["0", "01", "+1", "1.0", "1 +quit", "4294967296", ""] {
            let rejected = decode::<BranchQuery>(object(json!({"appId":invalid})))
                .is_ok_and(|query| query.app_id().is_err());
            assert!(rejected, "{invalid:?}");
        }
        for invalid in [
            json!({}),
            json!({"appId":896660}),
            json!({"appId":"896660","branch":"public"}),
            json!({"appId":"896660","environment":{},"extra":true}),
            json!({"appId":"896660","environment":{"steamcmdDirectory":"C:\\SteamCMD","extra":1}}),
        ] {
            assert!(
                decode::<BranchQuery>(object(invalid.clone())).is_err(),
                "{invalid}"
            );
        }
        assert!(
            decode::<BranchQuery>(object(
                json!({"appId":"896660","environment":{"steamcmdDirectory":"C:\\SteamCMD"}})
            ))
            .is_ok()
        );
    }

    fn object(value: Value) -> Object {
        value.as_object().unwrap().clone()
    }
}
