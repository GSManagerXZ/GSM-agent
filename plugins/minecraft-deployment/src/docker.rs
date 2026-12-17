use crate::{
    model::{engine_id, error, full_image_id},
    state::Store,
};
use gsm_plugin_sdk::{
    BridgeCapability, BridgeError, BridgeMessage, BridgeStream, CallCode, CallError, Object,
    TaskContext,
};
use serde_json::{Value, json};
use std::{path::Path, time::Duration};
use uuid::Uuid;

const PROVIDER: &str = "process.docker";
const CONTRACT: &str = "minecraft.deployment.helper";
const PREFLIGHT: &str = "minecraftPreflight";
const RUN: &str = "minecraftRun";
/// 没有部署记录的实例：查询其当前容器的镜像与 Engine，供受管发布固定预期镜像。
const INSTANCE_IMAGE: &str = "minecraftImage";
pub(crate) const IMAGE: &str = "docker.io/xiaozhu674/game_container:minecraft-java-latest";
const MAJORS: [u32; 6] = [8, 11, 16, 17, 21, 25];
const CHANGED: &str =
    "[MC_IMAGE_CHANGED] 目标 Docker Engine 或准确标签的镜像 ID 已变化；请刷新后重新选择";
const UNAVAILABLE: &str = "[MC_IMAGE_UNAVAILABLE] 未核实 Linux amd64 的 Minecraft 项目镜像，或其标签正在维护；请检查环境后刷新";
const UNKNOWN: &str =
    "[MC_HELPER_UNKNOWN] 未确认原 Minecraft helper 已停止并清理；请核对原任务，不要重发";
const FAILED: &str =
    "[MC_HELPER_FAILED] Minecraft 镜像内安装器未完成；保留部署目录，请核对原任务及目录后处理";

pub(crate) fn import() -> BridgeCapability {
    BridgeCapability {
        provider_id: PROVIDER.into(),
        contract: CONTRACT.into(),
        version: 1,
        operations: vec![PREFLIGHT.into(), RUN.into(), INSTANCE_IMAGE.into()],
    }
}

pub(crate) async fn preflight(context: &TaskContext) -> Value {
    let supported = cfg!(all(target_os = "linux", target_arch = "x86_64"));
    if supported {
        let seen = tokio::time::timeout(Duration::from_secs(6), async {
            let mut stream = context
                .bridge
                .open(PROVIDER, CONTRACT, 1, PREFLIGHT, Object::new())
                .await?;
            complete(&mut stream).await
        })
        .await;
        if let Ok(Ok(seen)) = seen
            && seen.get("ready") == Some(&Value::Bool(true))
            && seen.get("reference") == Some(&json!(IMAGE))
            && seen
                .get("engineId")
                .and_then(Value::as_str)
                .is_some_and(engine_id)
            && seen
                .get("expectedImageId")
                .and_then(Value::as_str)
                .is_some_and(full_image_id)
            && seen.get("javaMajors") == Some(&json!(MAJORS))
        {
            return Value::Object(seen);
        }
    }
    json!({"ready":false,"reference":IMAGE,"reason":if supported { UNAVAILABLE } else { "此节点平台不支持 Linux amd64 Docker Minecraft 部署" }})
}

pub(crate) fn task_id(context: &TaskContext) -> Result<Uuid, CallError> {
    context
        .task_id
        .as_deref()
        .and_then(|id| Uuid::parse_str(id).ok())
        .filter(|id| !id.is_nil())
        .ok_or_else(|| error(CallCode::Internal, "未获得可核对的 Minecraft 部署任务 UUID"))
}

// 受管发布只在 Linux 存在；Windows 上这些代码仅由单元测试使用。
/// 实例当前容器实际使用的镜像（完整 ID）与 Engine。
#[cfg(any(target_os = "linux", test))]
pub(crate) struct InstanceImage {
    pub(crate) engine_id: String,
    pub(crate) image_id: String,
}

/// 没有部署记录的 Docker 实例没有可查的镜像记录；由 Docker 插件按实例、修订号和原容器回报。
#[cfg(target_os = "linux")]
pub(crate) async fn instance_image(
    context: &TaskContext,
    instance: Uuid,
    revision: &str,
) -> Result<InstanceImage, CallError> {
    let unavailable = |detail: String| {
        error(
            CallCode::Unavailable,
            format!(
                "[MC_IMAGE_UNAVAILABLE] 无法核实实例当前镜像（{detail}）；请核对 process.docker 版本、原容器及其停止状态"
            ),
        )
    };
    let input = json!({"instanceId": instance, "revision": revision});
    let reply = tokio::time::timeout(Duration::from_secs(15), async {
        let mut stream = context
            .bridge
            .open(
                PROVIDER,
                CONTRACT,
                1,
                INSTANCE_IMAGE,
                input.as_object().unwrap().clone(),
            )
            .await?;
        complete(&mut stream).await
    })
    .await
    .map_err(|_| unavailable("查询超时".into()))?
    .map_err(|e| unavailable(format!("{}：{}", e.code, e.message)))?;
    image_reply(reply, instance, unavailable)
}

/// 解析 `minecraftImage` 回执：实例当前容器的完整镜像 ID 与 Engine。运行用户必须一并给出且是
/// 确定的 `uid:gid`：受管发布靠它核对原容器运行用户就是目标目录属主，不核对用户的旧版
/// Docker 插件不能代写。
#[cfg(any(target_os = "linux", test))]
fn image_reply(
    reply: Object,
    instance: Uuid,
    unavailable: impl Fn(String) -> CallError,
) -> Result<InstanceImage, CallError> {
    let field = |name: &str, valid: fn(&str) -> bool| {
        reply
            .get(name)
            .and_then(Value::as_str)
            .filter(|value| valid(value))
            .map(str::to_owned)
    };
    let engine_id =
        field("engineId", engine_id).ok_or_else(|| unavailable("回执缺少 Engine".into()))?;
    let image_id =
        field("imageId", full_image_id).ok_or_else(|| unavailable("回执缺少完整镜像 ID".into()))?;
    if field("user", numeric_user).is_none() {
        return Err(unavailable(
            "回执缺少可核实为 uid:gid 的原容器运行用户".into(),
        ));
    }
    if reply.get("instanceId") != Some(&json!(instance)) {
        return Err(unavailable("回执不属于目标实例".into()));
    }
    Ok(InstanceImage {
        engine_id,
        image_id,
    })
}

/// Docker 运行用户写成确定的 `uid:gid`；只给 uid、用户名或附加组都无法核实属主。
#[cfg(any(target_os = "linux", test))]
fn numeric_user(value: &str) -> bool {
    value.split_once(':').is_some_and(|(uid, gid)| {
        !uid.is_empty()
            && !gid.is_empty()
            && uid
                .bytes()
                .chain(gid.bytes())
                .all(|byte| byte.is_ascii_digit())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reply(user: Option<Value>) -> Object {
        let mut reply = json!({"instanceId": Uuid::nil(), "engineId": "engine", "imageId": format!("sha256:{}", "a".repeat(64))})
            .as_object()
            .unwrap()
            .clone();
        if let Some(user) = user {
            reply.insert("user".into(), user);
        }
        reply
    }

    #[test]
    fn instance_image_reply_must_confirm_the_numeric_running_user() {
        let unavailable = |detail: String| error(CallCode::Unavailable, detail);
        for user in ["0:0", "1000:1000"] {
            let Ok(image) = image_reply(reply(Some(json!(user))), Uuid::nil(), unavailable) else {
                panic!("{user} 应当通过");
            };
            assert_eq!(image.image_id, format!("sha256:{}", "a".repeat(64)));
            assert_eq!(image.engine_id, "engine");
        }
        for missing in [
            None,
            Some(json!(null)),
            Some(json!("")),
            Some(json!("1000")),
            Some(json!("minecraft")),
            Some(json!("minecraft:minecraft")),
            Some(json!("1000:1000:1001")),
            Some(json!("+1000:1000")),
        ] {
            match image_reply(reply(missing.clone()), Uuid::nil(), unavailable) {
                Err(failure)
                    if matches!(failure.code, CallCode::Unavailable)
                        && failure.message.contains("运行用户") =>
                {
                    ()
                }
                other => panic!(
                    "{missing:?} 应当以运行用户不可核实拒绝：{}",
                    other
                        .map(|_| ())
                        .err()
                        .map(|e| e.message)
                        .unwrap_or_default()
                ),
            }
        }
        let mut other = reply(Some(json!("0:0")));
        other.insert("instanceId".into(), json!(Uuid::new_v4()));
        assert!(image_reply(other, Uuid::nil(), unavailable).is_err());
        let mut other = reply(Some(json!("0:0")));
        other.remove("imageId");
        assert!(image_reply(other, Uuid::nil(), unavailable).is_err());
    }
}

pub(crate) struct Image<'a> {
    pub(crate) engine_id: &'a str,
    pub(crate) expected_image_id: &'a str,
    pub(crate) major: u32,
}

impl Image<'_> {
    pub(crate) async fn run(
        &self,
        store: &Store,
        directory: &Path,
        stage: Value,
        timeout: Duration,
        context: &TaskContext,
    ) -> Result<(), CallError> {
        if !cfg!(all(target_os = "linux", target_arch = "x86_64")) {
            return Err(error(CallCode::Unavailable, UNAVAILABLE));
        }
        if !MAJORS.contains(&self.major) {
            return Err(error(
                CallCode::Unavailable,
                "[MC_JAVA_MAJOR_MISMATCH] 项目镜像不提供要求的 Java 主版本；请选择匹配的受管 JDK",
            ));
        }
        if context.is_cancellation_requested() {
            return Err(context.complete_cancelled());
        }
        let task = task_id(context)?;
        let nonce = Uuid::new_v4();
        let input = json!({"taskId":task,"nonce":nonce,"engineId":self.engine_id,
            "expectedImageId":self.expected_image_id,"directory":directory,"javaMajor":self.major,
            "stage":stage,"timeoutSeconds":timeout.as_secs()});
        let claim = tempfile::Builder::new()
            .prefix("mc-helper-")
            .tempfile_in(store.staging(task)?)
            .map_err(|_| error(CallCode::Unavailable, FAILED))?;
        let bytes = serde_json::to_vec(&input).map_err(|_| error(CallCode::Internal, FAILED))?;
        std::fs::write(claim.path(), bytes).map_err(|_| error(CallCode::Unavailable, FAILED))?;
        let result = invoke(context, &input, claim.path(), timeout)
            .await
            .map_err(bridge_error)?;
        let cancelled = result
            .get("cancelled")
            .and_then(Value::as_bool)
            .ok_or_else(|| error(CallCode::OutcomeUnknown, UNKNOWN))?;
        let timed_out = result
            .get("timedOut")
            .and_then(Value::as_bool)
            .ok_or_else(|| error(CallCode::OutcomeUnknown, UNKNOWN))?;
        let exit = result
            .get("exit")
            .and_then(Value::as_i64)
            .ok_or_else(|| error(CallCode::OutcomeUnknown, UNKNOWN))?;
        if cancelled || context.is_cancellation_requested() {
            return Err(context.complete_cancelled());
        }
        if timed_out {
            return Err(error(
                CallCode::Unavailable,
                "[MC_HELPER_FAILED] Minecraft helper 超时，已停止并清理原容器；请核对部署目录后重试",
            ));
        }
        match exit {
            0 => Ok(()),
            90 => Err(error(
                CallCode::Unavailable,
                "[MC_IMAGE_UNAVAILABLE] 项目镜像内的 Java 无法执行；请核对已安装镜像",
            )),
            91 => Err(error(CallCode::Unavailable, crate::java::MAJOR_MISMATCH)),
            _ => Err(error(CallCode::Unavailable, FAILED)),
        }
    }
}

pub(crate) async fn invoke(
    context: &TaskContext,
    input: &Value,
    claim: &Path,
    timeout: Duration,
) -> Result<Object, BridgeError> {
    let mut wire = input.as_object().unwrap().clone();
    wire.insert(
        "claim".into(),
        json!(claim.file_name().and_then(|name| name.to_str())),
    );
    let mut stream = context
        .bridge
        .open(PROVIDER, CONTRACT, 1, RUN, wire)
        .await?;
    let result = tokio::time::timeout(timeout + Duration::from_secs(90), async {
        let first = tokio::select! {
            result = stream.recv() => result?,
            _ = context.cancelled() => {
                stream.send_event(Object::from_iter([("cancel".into(), json!(true))])).await?;
                tokio::time::timeout(Duration::from_secs(75), stream.recv()).await
                    .map_err(|_| BridgeError::new("helperUnknown", UNKNOWN))??
            }
        };
        finish(first, &mut stream).await
    })
    .await
    .map_err(|_| BridgeError::new("helperUnknown", UNKNOWN))??;
    if [
        "taskId",
        "nonce",
        "engineId",
        "expectedImageId",
        "javaMajor",
    ]
    .iter()
    .any(|key| result.get(*key) != input.get(*key))
        || result.get("cleaned") != Some(&json!(true))
    {
        return Err(BridgeError::new("helperUnknown", UNKNOWN));
    }
    Ok(result)
}

#[cfg(target_os = "linux")]
pub(crate) async fn recover_publication(
    ctx: &TaskContext,
    task: Uuid,
    nonce: Uuid,
) -> Result<(), BridgeError> {
    let input = json!({"recoverPublication":{"taskId":task,"nonce":nonce}});
    tokio::time::timeout(Duration::from_secs(45), async {
        let mut stream = ctx
            .bridge
            .open(
                PROVIDER,
                CONTRACT,
                1,
                RUN,
                input.as_object().unwrap().clone(),
            )
            .await?;
        let reply = complete(&mut stream).await?;
        if Value::Object(reply) != json!({"taskId":task,"nonce":nonce,"cleaned":true}) {
            return Err(BridgeError::new("helperUnknown", UNKNOWN));
        }
        Ok(())
    })
    .await
    .map_err(|_| BridgeError::new("helperUnknown", UNKNOWN))?
}

async fn complete(stream: &mut BridgeStream) -> Result<Object, BridgeError> {
    let first = stream.recv().await?;
    finish(first, stream).await
}

async fn finish(
    first: Option<BridgeMessage>,
    stream: &mut BridgeStream,
) -> Result<Object, BridgeError> {
    match first {
        Some(BridgeMessage::Event(reply)) if stream.recv().await?.is_none() => Ok(reply),
        _ => Err(BridgeError::new("helperUnknown", UNKNOWN)),
    }
}

fn bridge_error(failure: BridgeError) -> CallError {
    match failure.code.as_str() {
        "imageChanged" => error(CallCode::Unavailable, CHANGED),
        "missing" | "disabled" | "notReady" | "incompatible" | "imageUnavailable" => {
            error(CallCode::Unavailable, UNAVAILABLE)
        }
        "helperFailed" | "invalidArgument" => error(CallCode::Unavailable, FAILED),
        _ => error(CallCode::OutcomeUnknown, UNKNOWN),
    }
}
