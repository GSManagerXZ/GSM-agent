use gsm_plugin_sdk::{
    BridgeCapability, BridgeError, BridgeMessage, CallCode, CallError, Object, TaskContext,
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::time::Duration;
use uuid::Uuid;

const PROVIDER: &str = "process.native";
const CONTRACT: &str = "gsm.jdk-guard";
const PROBE: &str = "jdkProbe";
const REMOVE: &str = "jdkRemove";

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct Request {
    environment_id: Uuid,
}

pub fn import() -> BridgeCapability {
    BridgeCapability {
        provider_id: PROVIDER.into(),
        contract: CONTRACT.into(),
        version: 1,
        operations: vec![PROBE.into(), REMOVE.into()],
    }
}

async fn request(
    ctx: &TaskContext,
    operation: &str,
    input: Object,
    budget: Duration,
) -> Result<Object, BridgeError> {
    let result = tokio::time::timeout(budget, async {
        let mut stream = ctx
            .bridge
            .open(PROVIDER, CONTRACT, 1, operation, input)
            .await?;
        match stream.recv().await? {
            Some(BridgeMessage::Event(event)) if stream.recv().await?.is_none() => Ok(event),
            _ => Err(BridgeError::new("invalidReply", "未收到完整守卫回执")),
        }
    })
    .await;
    result.unwrap_or_else(|_| Err(BridgeError::new("timedOut", "等待守卫回执超时")))
}

pub async fn ready(ctx: &TaskContext) -> bool {
    request(ctx, PROBE, Object::new(), Duration::from_secs(3))
        .await
        .is_ok_and(|answer| answer.get("ready") == Some(&Value::Bool(true)))
}

fn unavailable() -> CallError {
    CallError {
        code: CallCode::Unavailable,
        message: "[JDK_GUARD_UNAVAILABLE] 未确认原生 Runner 的卸载保护，请排空旧 Runner 并重新加载"
            .into(),
    }
}

fn unknown() -> CallError {
    CallError {
        code: CallCode::OutcomeUnknown,
        message: "[JDK_OUTCOME_UNKNOWN] 未确认安装目录已完整移除，请核对原任务与清单，不要重发"
            .into(),
    }
}

fn failure(error: BridgeError) -> CallError {
    // 已知宿主路由拒绝一定发生于派发之前；其他传输错误不能据此重发。
    match error.code.as_str() {
        "disabled" | "missing" | "notReady" | "incompatible" => unavailable(),
        "jdkRejected" => {
            let message = match error.message.split_once(']').map(|(key, _)| key) {
                Some("[JDK_BOUND") => "[JDK_BOUND] 仍有原生实例绑定此 JDK，请先解除绑定",
                Some("[JDK_IN_USE") => {
                    "[JDK_IN_USE] 启动中或正在运行的原生代次仍使用此 JDK，请先停止"
                }
                Some("[JDK_USAGE_UNKNOWN") => {
                    "[JDK_USAGE_UNKNOWN] 无法确认旧代或未受隔离的进程已全部退出，未移除 JDK"
                }
                Some("[JDK_NOT_MANAGED") => {
                    "[JDK_NOT_MANAGED] 找不到可确认属于本节点的受管 JDK 安装，未移除"
                }
                Some("[JDK_BUSY") => "[JDK_BUSY] 此 JDK 安装或卸载在途，或安装维护锁不可用，未移除",
                Some("[JDK_GUARD_UNAVAILABLE") => return unavailable(),
                _ => return unknown(),
            };
            CallError {
                code: CallCode::Unavailable,
                message: message.into(),
            }
        }
        _ => unknown(),
    }
}

pub async fn run(ctx: &TaskContext, input: Request) -> Result<Value, CallError> {
    let id = input.environment_id;
    if id.is_nil() {
        return Err(CallError::invalid("environmentId 不能为全零 UUID"));
    }
    if !ready(ctx).await {
        return Err(unavailable());
    }
    let input = json!({"environmentId":id});
    let answer = request(
        ctx,
        REMOVE,
        input.as_object().unwrap().clone(),
        Duration::from_secs(125),
    )
    .await
    .map_err(failure)?;
    if answer.get("environmentId") != input.get("environmentId")
        || answer.get("removed") != Some(&Value::Bool(true))
    {
        return Err(unknown());
    }
    Ok(json!({"environmentId":id,"removed":true}))
}
