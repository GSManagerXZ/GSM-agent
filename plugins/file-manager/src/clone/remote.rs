//! 源先打完整 TAR，目标下载核验后才开始暂存；签票和字节仍走原文件传输入口。
mod archive;
mod http;
#[cfg(test)]
mod tests;
use super::{confirm_target_binding, target_file_view, unknown_stop, validate_excludes};
use crate::{
    directory::{self, View},
    management::{Manager, action, fs_error, response, submission_error, unavailable, valid_path},
};
use gsm_file_access::{Access, DirectoryBinding, DirectoryProof};
use gsm_plugin_sdk::{Action, Call, CallError, Object, TaskContext, file_transfer::valid_key};
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    fs::File,
    io::{self, Read},
    path::Path,
    sync::Mutex,
    time::{Duration, Instant},
};
use tokio::task::spawn_blocking;
use uuid::Uuid;

const PROBE: &str = "file.cloneDirectory.probe";
const EXPORT_SUBMIT: &str = "file.cloneDirectory.export.submit";
const IMPORT_SUBMIT: &str = "file.cloneDirectory.import.submit";
pub const EXPORT: &str = "file.cloneDirectory.export";
pub const IMPORT: &str = "file.cloneDirectory.import";
const PROBE_PREFIX: &str = "gsm-clone-probe:";
const ARCHIVE_PREFIX: &str = "gsm-clone-export:";

struct Artifact {
    source: DirectoryBinding,
    file: File,
    size: u64,
    expires: Instant,
}

/// 仅持有匿名文件句柄和一次性 URL；换代时不可重建，不从任务库重放票据。
#[derive(Default)]
pub struct Cache {
    exports: Mutex<HashMap<String, Artifact>>,
    urls: Mutex<HashMap<String, (Instant, String)>>,
}
impl Cache {
    pub fn expire(&self) {
        let now = Instant::now();
        self.exports
            .lock()
            .unwrap()
            .retain(|_, item| item.expires > now);
        self.urls.lock().unwrap().retain(|_, (end, _)| *end > now);
    }
}

pub fn is_transfer(path: &str) -> bool {
    path.starts_with(PROBE_PREFIX) || path.starts_with(ARCHIVE_PREFIX)
}

fn probe_bytes(node: Uuid, nonce: &str) -> Vec<u8> {
    format!("{node}:{nonce}").into_bytes()
}

fn gone() -> io::Error {
    io::Error::new(
        io::ErrorKind::NotFound,
        "克隆档案已过期、已读取或文件插件已重载，请核对原任务后重新克隆",
    )
}

pub fn inspect(manager: &Manager, path: &str) -> io::Result<(String, u64)> {
    let generation = manager.access().generation()?;
    if let Some(nonce) = path.strip_prefix(PROBE_PREFIX).filter(|s| valid_key(s)) {
        if !manager.access().import_available(&generation)? {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "源执行器不支持跨节点克隆，请同批更新文件组件",
            ));
        }
        return Ok((generation, probe_bytes(manager.node(), nonce).len() as u64));
    }
    let (binding, size) = {
        let items = manager.remote.exports.lock().unwrap();
        let item = items
            .get(path)
            .filter(|item| item.expires > Instant::now())
            .ok_or_else(gone)?;
        (item.source.clone(), item.size)
    };
    if binding.generation != generation
        || manager
            .access()
            .bind_directory(&binding.file_path, &generation, false, false)?
            != binding
    {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "源目录身份或授权已变，未传输克隆档案",
        ));
    }
    Ok((generation, size))
}

pub fn take(
    manager: &Manager,
    path: &str,
    generation: &str,
) -> io::Result<(u64, String, Box<dyn Read + Send>)> {
    let (actual, size) = inspect(manager, path)?;
    if actual != generation {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "文件授权已变更，请重新预检",
        ));
    }
    if let Some(nonce) = path.strip_prefix(PROBE_PREFIX) {
        return Ok((
            size,
            "probe".into(),
            Box::new(io::Cursor::new(probe_bytes(manager.node(), nonce))),
        ));
    }
    let item = manager
        .remote
        .exports
        .lock()
        .unwrap()
        .remove(path)
        .filter(|item| item.expires > Instant::now())
        .ok_or_else(gone)?;
    Ok((size, "clone.tar".into(), Box::new(item.file)))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Probe {
    node_id: Uuid,
    source_node_id: Uuid,
    nonce: String,
    url: String,
    certificate_sha256: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Export {
    node_id: Uuid,
    source: String,
    #[serde(default)]
    source_view: View,
    generation: String,
    expected_source_proof: DirectoryProof,
    #[serde(default)]
    exclude_top_level: Vec<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Import {
    node_id: Uuid,
    source_node_id: Uuid,
    generation: String,
    target: String,
    #[serde(default)]
    target_view: View,
    #[serde(deserialize_with = "tar_size")]
    size: u64,
    sha256: String,
    certificate_sha256: Option<String>,
}

// Protobuf Struct 将数字一律编码为 double，不能直接按 JSON u64 解码，也不能四舍五入。
fn tar_size<'de, D: serde::Deserializer<'de>>(input: D) -> Result<u64, D::Error> {
    let value = f64::deserialize(input)?;
    if value.fract() != 0.0
        || !(1536.0..(1u64 << 53) as f64).contains(&value)
        || !(value as u64).is_multiple_of(512)
    {
        return Err(serde::de::Error::custom(
            "TAR 长度不是可精确表示的整块字节数",
        ));
    }
    Ok(value as u64)
}

fn decode<T: DeserializeOwned>(input: &Object) -> Result<T, CallError> {
    // 反序列化错误可能包含票据正文，不能原样回传。
    serde_json::from_value(Value::Object(input.clone()))
        .map_err(|_| CallError::invalid("跨节点克隆参数不完整或类型错误，请核对节点和目录参数"))
}

fn check_node(node: Uuid, supplied: Uuid, source: Option<Uuid>) -> Result<(), CallError> {
    if node != supplied || source.is_some_and(|id| id.is_nil() || id == node) {
        return Err(CallError::invalid(
            "跨节点克隆的节点身份不匹配，请重新选择源和目标",
        ));
    }
    Ok(())
}

fn check_generation(access: &Access, generation: &str) -> Result<(), CallError> {
    if generation.is_empty()
        || generation.len() > 128
        || access.generation().map_err(fs_error)? != generation
    {
        return Err(CallError::invalid("文件授权已变更，请重新核对目录后重试"));
    }
    if !access.import_available(generation).map_err(fs_error)? {
        return Err(unavailable(
            "文件执行器不支持跨节点克隆，请同批更新文件插件和执行器后重试",
        ));
    }
    Ok(())
}

fn destination(access: &Access, req: &Import) -> Result<(String, DirectoryProof), CallError> {
    check_generation(access, &req.generation)?;
    let target = Path::new(valid_path(&req.target)?);
    let invalid = || CallError::invalid("目标必须是有效的新目录，请核对名称和父目录");
    let name = target
        .file_name()
        .and_then(|v| v.to_str())
        .ok_or_else(invalid)?;
    if !req.target.ends_with(name) || (cfg!(windows) && crate::archive::paths::windows_alias(name))
    {
        return Err(invalid());
    }
    let parent = target.parent().and_then(Path::to_str).ok_or_else(invalid)?;
    let bound = access
        .bind_directory(
            parent,
            &req.generation,
            false,
            req.target_view == View::Host,
        )
        .map_err(fs_error)?;
    if bound.proof.birth.is_none() {
        return Err(CallError::invalid(
            "目标父目录缺少创建时间，无法安全核实，请改选目录",
        ));
    }
    let path = target_file_view(&bound.file_path, name)?;
    match access.stat(&path, &req.generation) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok((path, bound.proof)),
        Err(e) => Err(fs_error(e)),
        Ok(_) => Err(CallError::invalid("目标已存在，未覆盖，请选择新目录")),
    }
}

fn cancelled(ctx: &TaskContext) -> Result<(), CallError> {
    if ctx.is_cancellation_requested() {
        Err(ctx.complete_cancelled())
    } else {
        Ok(())
    }
}

pub(crate) async fn handle(
    manager: &Manager,
    mut call: Call,
    ctx: TaskContext,
) -> Result<Object, CallError> {
    let access = manager.access().recursive();
    let node = manager.node();
    let task = match call.action.as_str() {
        PROBE => {
            let req: Probe = decode(&call.input)?;
            check_node(node, req.node_id, Some(req.source_node_id))?;
            if !valid_key(&req.nonce) {
                return Err(CallError::invalid("预检随机值无效，请重新预检"));
            }
            let endpoint = http::Endpoint::parse(&req.url, req.certificate_sha256.as_deref())?;
            manager
                .bridge_short(move || {
                    check_generation(&access, &access.generation().map_err(fs_error)?)
                })
                .await?;
            let expected = probe_bytes(req.source_node_id, &req.nonce);
            let mut bytes = Vec::new();
            tokio::time::timeout(
                Duration::from_secs(4),
                endpoint.get(expected.len() as u64, &mut bytes),
            )
            .await
            .map_err(|_| {
                unavailable("从目标连接源节点超时，请检查对外地址、端口和防火墙后重试")
            })??;
            if bytes != expected {
                return Err(CallError::invalid(
                    "预检响应不是指定源节点，请核对对外地址和端口",
                ));
            }
            return Ok(response(
                json!({"nodeId":node,"sourceNodeId":req.source_node_id,"reachable":true}),
            ));
        }
        EXPORT_SUBMIT | EXPORT => {
            let mut req: Export = decode(&call.input)?;
            check_node(node, req.node_id, None)?;
            valid_path(&req.source)?;
            req.exclude_top_level = validate_excludes(&req.exclude_top_level)?;
            if call.action == EXPORT {
                if !ctx.is_running_task() {
                    return Err(CallError::invalid("请提交持久导出任务"));
                }
                let _permit = manager.clone_permit().await?;
                let check = ctx.clone();
                let (item, receipt) = spawn_blocking(move || archive::export(&access, req, &check))
                    .await
                    .map_err(|_| unknown_stop())??;
                cancelled(&ctx)?;
                manager
                    .remote
                    .exports
                    .lock()
                    .unwrap()
                    .insert(receipt["transferPath"].as_str().unwrap().into(), item);
                return Ok(receipt);
            }
            manager
                .bridge_short(move || archive::bind_source(&access, &req).map(drop))
                .await?;
            EXPORT
        }
        IMPORT_SUBMIT | IMPORT => {
            let running = call.action == IMPORT;
            let secret = call
                .input
                .remove(if running { "inputRef" } else { "url" })
                .and_then(|value| value.as_str().map(str::to_owned))
                .ok_or_else(|| CallError::invalid("克隆缺少源传输票据"))?;
            let parent = if running {
                call.input.remove("parentProof")
            } else {
                None
            };
            let req: Import = decode(&call.input)?;
            check_node(node, req.node_id, Some(req.source_node_id))?;
            if req.sha256.len() != 64 || !req.sha256.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Err(CallError::invalid("源 TAR 长度或摘要无效，请核对导出回执"));
            }
            if running {
                if !ctx.is_running_task() {
                    return Err(CallError::invalid("请提交持久导入任务"));
                }
                let proof: DirectoryProof =
                    serde_json::from_value(parent.unwrap_or(Value::Null))
                        .map_err(|_| CallError::invalid("缺少目标父目录证明"))?;
                let _permit = manager.clone_permit().await?;
                cancelled(&ctx)?;
                let (_, url) = manager
                    .remote
                    .urls
                    .lock()
                    .unwrap()
                    .remove(&secret)
                    .filter(|(end, _)| *end > Instant::now())
                    .ok_or_else(|| {
                        unavailable("克隆票据已过期或插件已重载，未导入，请核对原任务后重新克隆")
                    })?;
                let endpoint = http::Endpoint::parse(&url, req.certificate_sha256.as_deref())?;
                return spawn_blocking(move || {
                    archive::import(&access, req, proof, endpoint, &ctx)
                })
                .await
                .map_err(|_| unknown_stop())?;
            }
            http::Endpoint::parse(&secret, req.certificate_sha256.as_deref())?;
            let (_, proof) = manager
                .bridge_short(move || destination(&access, &req))
                .await?;
            let key = hex::encode(
                Sha256::new()
                    .chain_update(&call.request_id)
                    .chain_update(&secret)
                    .finalize(),
            );
            call.input.insert("inputRef".into(), json!(key));
            call.input.insert("parentProof".into(), json!(proof));
            manager
                .remote
                .urls
                .lock()
                .unwrap()
                .insert(key, (Instant::now() + Duration::from_secs(90), secret));
            IMPORT
        }
        _ => return Err(CallError::unknown_action()),
    };
    let snapshot = ctx
        .tasks
        .submit(task, call.request_id, call.input)
        .await
        .map_err(submission_error)?;
    Ok(response(json!({"taskId":snapshot.task_id})))
}

pub(crate) fn actions() -> Vec<Action> {
    let node = ("nodeId", "string");
    let source = ("sourceNodeId", "string");
    let url = ("url", "string");
    let pin = ("certificateSha256", "string");
    let submit = json!({"taskId":{"type":"string"}});
    let export = [
        node,
        ("source", "string"),
        ("sourceView", "string"),
        ("generation", "string"),
        ("expectedSourceProof", "object"),
        ("excludeTopLevel", "array"),
    ];
    let er = ["nodeId", "source", "generation", "expectedSourceProof"];
    let mut import = vec![
        node,
        source,
        ("target", "string"),
        ("targetView", "string"),
        ("generation", "string"),
        ("size", "integer"),
        ("sha256", "string"),
        pin,
        url,
    ];
    let mut ir = vec![
        "nodeId",
        "sourceNodeId",
        "target",
        "generation",
        "size",
        "sha256",
        "url",
    ];
    let request = action(IMPORT_SUBMIT, &import, &ir, submit.clone());
    import.pop();
    ir.pop();
    import.extend([("inputRef", "string"), ("parentProof", "object")]);
    ir.extend(["inputRef", "parentProof"]);
    vec![
        action(
            PROBE,
            &[node, source, ("nonce", "string"), url, pin],
            &["nodeId", "sourceNodeId", "nonce", "url"],
            json!({"nodeId":{"type":"string"},"sourceNodeId":{"type":"string"},"reachable":{"type":"boolean"}}),
        ),
        action(EXPORT_SUBMIT, &export, &er, submit),
        action(
            EXPORT,
            &export,
            &er,
            json!({"nodeId":{"type":"string"},"source":directory::binding_schema(),"transferPath":{"type":"string"},"size":{"type":"integer"},"sha256":{"type":"string"},"entries":{"type":"integer"},"bytes":{"type":"integer"},"excludedTopLevel":{"type":"array"}}),
        ),
        request,
        action(
            IMPORT,
            &import,
            &ir,
            json!({"nodeId":{"type":"string"},"sourceNodeId":{"type":"string"},"target":directory::binding_schema(),"canonicalHostPath":{"type":"string"},"entries":{"type":"integer"},"bytes":{"type":"integer"}}),
        ),
    ]
}
