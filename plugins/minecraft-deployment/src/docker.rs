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
        operations: vec![PREFLIGHT.into(), RUN.into()],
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
