mod archive;
mod directories;
mod inspect;
mod journal;
mod nbt;
mod properties;
pub(crate) mod references;
#[cfg(test)]
mod tests;

use crate::{
    instance,
    management::{Manager, action, fs_error, join, response, submission_error},
    tree,
};
use anyhow::{Context, Result, bail, ensure};
use gsm_file_access::{Access, DirectoryBinding, DirectoryProof, Entry, EntryKind, WriteMode};
use gsm_plugin_sdk::{Action, Call, CallError, Object, TaskContext};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    fmt,
    fs::File,
    io::{self, Read, Seek, Write},
    path::{Path, PathBuf},
};
use uuid::Uuid;

pub(crate) const ACTION: &str = "file.instanceSave";
pub const TASK: &str = "file.instanceSave.task";
pub(crate) const CAPABILITIES: &str = "file.instanceSaveCapabilities";
pub(crate) const ROOT: &str = ".gsm-mc-saves";
pub(crate) const BACKUPS: &str = ".gsm-game-backups";
const MAX_DIRECTORIES: usize = 64;
/// Maximum number of item entries one paginated `inspect` call verifies.
const ITEMS_PAGE: u32 = 200;
const OPS: [&str; 7] = [
    "inspect",
    "normalize",
    "pack",
    "activate",
    "delete",
    "recover",
    "cleanup",
];

pub(crate) fn actions() -> Vec<Action> {
    let mut fields = vec![("scope", "object")];
    for name in [
        "operation",
        "edition",
        "layoutHint",
        "requestId",
        "opId",
        "libraryId",
        "instanceId",
        "saveId",
        "inputRelPath",
        "name",
        "note",
        "source",
        "mode",
        "expectedSha256",
        "expectedLevelName",
        "guardSaveId",
        "replaceGuardSaveId",
        "exportOpId",
        "targetOpId",
        "action",
        "itemsCursor",
    ] {
        fields.push((name, "string"));
    }
    fields.push(("includeItems", "boolean"));
    fields.push(("itemsLimit", "integer"));
    fields.push(("backupDirectories", "array"));
    let required = ["scope", "operation", "edition", "layoutHint"];
    vec![
        action(
            ACTION,
            &fields,
            &required,
            json!({"taskId":{"type":"string"},"levelName":{"type":"string"},"levelSource":{"type":"string"},"levelProblem":{"type":"string"},"propertiesRevision":{"type":"string"},"targetExists":{"type":"boolean"},"targetBytes":{"type":"integer"},"targetRoles":{"type":"array"},"library":{"type":"object"},"items":{"type":"array"},"itemsScanned":{"type":"boolean"},"nextItemsCursor":{"type":"string"},"pendingOps":{"type":"array"}}),
        ),
        action(TASK, &fields, &required, json!({})),
        action(
            CAPABILITIES,
            &[],
            &[],
            json!({"version":{"type":"integer"},"directoryBackupVersion":{"type":"integer"},"operations":{"type":"array"},"limits":{"type":"object"},"linuxIdentityPublish":{"type":"boolean"}}),
        ),
    ]
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Request {
    scope: DirectoryBinding,
    operation: String,
    edition: String,
    layout_hint: String,
    request_id: Option<Uuid>,
    op_id: Option<Uuid>,
    library_id: Option<Uuid>,
    save_id: Option<Uuid>,
    input_rel_path: Option<String>,
    mode: Option<String>,
    expected_sha256: Option<String>,
    expected_level_name: Option<String>,
    guard_save_id: Option<Uuid>,
    replace_guard_save_id: Option<Uuid>,
    export_op_id: Option<Uuid>,
    target_op_id: Option<Uuid>,
    action: Option<String>,
    include_items: Option<bool>,
    items_cursor: Option<String>,
    #[serde(default, deserialize_with = "de_items_limit")]
    items_limit: Option<u32>,
    #[serde(default)]
    name: String,
    #[serde(default)]
    note: String,
    #[serde(default)]
    source: String,
    // 缺省时不改变历史 Minecraft 请求的序列化和事务摘要。
    #[serde(skip_serializing_if = "Option::is_none")]
    instance_id: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    backup_directories: Option<Vec<String>>,
}
impl Request {
    fn root(&self) -> String {
        match self.instance_id {
            Some(id) => format!("{BACKUPS}/{id}"),
            None => ROOT.into(),
        }
    }
    fn bedrock(&self) -> bool {
        self.edition == "bedrock"
    }
    fn validate(&self) -> Result<()> {
        ce(instance::check_binding(&self.scope))?;
        if self.edition == "directories" {
            self.validate_directories()?;
        } else {
            ensure!(
                self.instance_id.is_none() && self.backup_directories.is_none(),
                "世界操作不能指定通用目录库"
            );
            ensure!(
                matches!(
                    (self.edition.as_str(), self.layout_hint.as_str()),
                    ("java", "single" | "split") | ("bedrock", "bedrock")
                ),
                "版别与布局不匹配"
            );
        }
        if self.operation == "inspect" {
            return Ok(());
        }
        let op = self.op_id.context("缺少 opId")?;
        ensure!(
            self.request_id.is_some() && self.name.len() + self.note.len() < 65536,
            "缺少 requestId 或元数据过长"
        );
        if let Some(sha) = &self.expected_sha256 {
            ensure!(valid_sha(sha), "SHA-256 格式错误")
        }
        match self.operation.as_str() {
            "normalize" => ensure!(
                self.save_id.is_some()
                    && self.source == "import"
                    && self.input_rel_path.as_deref() == Some(&format!("{ROOT}/txn/{op}/in.zip")),
                "导入编号、来源或路径不符"
            ),
            "pack" => ensure!(
                matches!(self.source.as_str(), "manual" | "scheduled")
                    && matches!(
                        (self.mode.as_deref(), self.save_id),
                        (Some("backup"), Some(_)) | (Some("export"), None)
                    ),
                "打包模式、来源或存档编号无效"
            ),
            "activate" => ensure!(
                self.expected_level_name.is_some()
                    && self.expected_sha256.is_some()
                    && self.save_id.is_some()
                    && self.save_id != self.guard_save_id
                    && (self.replace_guard_save_id.is_none()
                        || self.guard_save_id.is_some()
                            && self.guard_save_id != self.replace_guard_save_id),
                "切换缺少目标、摘要或保护包编号冲突"
            ),
            "delete" => ensure!(
                self.save_id.is_some() ^ self.export_op_id.is_some(),
                "删除必须指定唯一的存档或导出编号"
            ),
            "recover" | "cleanup" => {
                ensure!(
                    self.target_op_id.is_some() && self.target_op_id != self.op_id,
                    "恢复或清理必须指定原操作"
                );
                if self.operation == "recover" {
                    ensure!(
                        matches!(
                            self.action.as_deref(),
                            Some("recheck" | "rollback" | "finishCleanup")
                        ),
                        "恢复动作无效"
                    )
                }
            }
            _ => bail!("不支持的存档操作"),
        }
        if matches!(self.operation.as_str(), "normalize" | "pack" | "activate") {
            self.library_id.context("缺少 libraryId")?;
        }
        Ok(())
    }
}
fn valid_sha(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
}
/// Protobuf Struct numbers all arrive as doubles, so `itemsLimit` accepts any
/// precisely representable integral double in range and rejects the rest.
fn items_limit_of(value: Option<&Value>) -> Result<Option<u32>, String> {
    let Some(value) = value else {
        return Ok(None);
    };
    if value.is_null() {
        return Ok(None);
    }
    value
        .as_f64()
        .filter(|n| *n >= 1.0 && *n <= ITEMS_PAGE as f64 && n.fract() == 0.0)
        .map(|n| Ok(Some(n as u32)))
        .unwrap_or_else(|| Err("itemsLimit 必须为 1 至 200 的整数".into()))
}
fn de_items_limit<'de, D>(deserializer: D) -> Result<Option<u32>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    items_limit_of(Option::<Value>::deserialize(deserializer)?.as_ref())
        .map_err(serde::de::Error::custom)
}
fn ce<T>(r: Result<T, CallError>) -> Result<T> {
    r.map_err(|e| anyhow::anyhow!(e.message))
}
fn error(e: anyhow::Error) -> CallError {
    CallError::invalid(format!("存档操作失败：{e:#}"))
}

/// 协作取消哨兵。只由 `Fs::check` 在收到宿主取消请求时产生；只有在确认
/// 尚未发布、尚未提交，或已成功回滚并清理干净（无未决事务日志遗留）时，
/// 任务入口才把它映射为 `complete_cancelled()`。已提交或待恢复的真实
/// 状态绝不伪装成取消。
#[derive(Debug)]
pub(crate) struct Cancelled;
impl fmt::Display for Cancelled {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("存档任务已取消")
    }
}
impl std::error::Error for Cancelled {}

pub(crate) async fn handle(
    manager: &Manager,
    call: Call,
    context: TaskContext,
) -> Result<Object, CallError> {
    let access = manager.access().clone();
    if call.action == CAPABILITIES {
        if !call.input.is_empty() {
            return Err(CallError::invalid("能力查询不接受参数"));
        }
        return manager
            .bridge_short(move || {
                let generation = access.generation().map_err(fs_error)?;
                let linux = access
                    .identity_publish_available(&generation)
                    .map_err(fs_error)?;
                let version = u8::from(cfg!(windows) || linux);
                Ok(response(json!({
                    "version":version, "directoryBackupVersion":version, "operations":OPS,
                    "limits":{"maxBytes":tree::MAX_BYTES,"maxEntries":tree::MAX_ITEMS,
                        "maxDepth":tree::MAX_DEPTH,"maxDirectories":MAX_DIRECTORIES},
                    "linuxIdentityPublish":linux
                })))
            })
            .await;
    }
    let req: Request = serde_json::from_value(Value::Object(call.input.clone()))
        .map_err(|e| CallError::invalid(e.to_string()))?;
    req.validate().map_err(error)?;
    let state = PathBuf::from(
        std::env::var_os("GSM_NODE_STATE_DIRECTORY")
            .ok_or_else(|| CallError::invalid("缺少节点状态目录"))?,
    )
    .join("file-manager")
    .join(if req.instance_id.is_some() {
        "game-backups"
    } else {
        "mc-saves"
    });
    let work = Path::new(&req.scope.host_path);
    if work.starts_with(&state) || state.starts_with(work) {
        return Err(CallError::invalid("工作目录与插件私有日志重叠"));
    }
    let state = state.join(hex::encode(Sha256::digest(
        serde_json::to_vec(&req.scope.proof).unwrap(),
    )));
    let state = match req.instance_id {
        Some(id) => state.join(id.to_string()),
        None => state,
    };
    if call.action == TASK {
        if !context.is_running_task() || req.operation == "inspect" {
            return Err(CallError::invalid("请通过 file.instanceSave 提交写操作"));
        }
        let access = if let Some(quota) = &manager.quota {
            let cleanup = matches!(req.operation.as_str(), "delete" | "recover" | "cleanup");
            access.with_publication(crate::quota::SaveTransaction::new(quota, cleanup))
        } else {
            access
        };
        let permit = manager.bridge_bulk().await?;
        return join(tokio::task::spawn_blocking(move || {
            let _permit = permit;
            let bound = instance::open(&access, &req.scope).map_err(fs_error)?;
            let fs = Fs {
                access: &bound,
                req: &req,
                state: &state,
                context: Some(&context),
            };
            fs.execute().map(response).map_err(|e| {
                // 取消哨兵只产生于尚未发布且回滚清理干净（或尚未创建任何
                // 事务）的路径；此处才允许回执协作取消。提交成功一律返回
                // 真实结果，回滚失败按普通失败上报等待恢复。
                match e.downcast_ref::<Cancelled>() {
                    Some(_) => context.complete_cancelled(),
                    None => error(e),
                }
            })
        }))
        .await;
    }
    if req.operation == "inspect" {
        return manager
            .bridge_short(move || {
                let bound = instance::open(&access, &req.scope).map_err(fs_error)?;
                Fs {
                    access: &bound,
                    req: &req,
                    state: &state,
                    context: None,
                }
                .inspect()
                .map(response)
                .map_err(error)
            })
            .await;
    }
    manager
        .bridge_short(move || {
            instance::open(&access, &req.scope)
                .map(drop)
                .map_err(fs_error)
        })
        .await?;
    let snapshot = context
        .tasks
        .submit(TASK, call.request_id, call.input)
        .await
        .map_err(submission_error)?;
    Ok(response(json!({"taskId":snapshot.task_id})))
}

struct Fs<'a> {
    access: &'a Access,
    req: &'a Request,
    state: &'a Path,
    context: Option<&'a TaskContext>,
}
impl Fs<'_> {
    fn generation(&self) -> &str {
        &self.req.scope.generation
    }
    fn check(&self) -> Result<()> {
        if self
            .context
            .is_some_and(TaskContext::is_cancellation_requested)
        {
            bail!(Cancelled);
        }
        Ok(())
    }
    fn stat(&self, p: &str) -> io::Result<Entry> {
        self.access.stat(p, self.generation())
    }
    fn entry(&self, p: &str) -> Result<Option<Entry>> {
        match self.stat(p) {
            Ok(e) => Ok(Some(e)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e.into()),
        }
    }
    fn proof(&self, p: &str) -> Result<DirectoryProof> {
        Ok(self.access.instance_proof(p, self.generation())?)
    }
    fn directory(&self, p: &str) -> Result<bool> {
        if let Some(e) = self.entry(p)? {
            ensure!(e.kind == EntryKind::Directory, "目标不是目录：{p}");
            Ok(true)
        } else {
            Ok(false)
        }
    }
    fn mkdir(&self, p: &str) -> Result<()> {
        if !self.directory(p)? {
            self.access
                .mkdir(p, self.generation())
                .with_context(|| format!("创建存档目录 {p} 失败，请核对节点实际写权限后重试"))?;
        }
        Ok(())
    }
    fn small(&self, p: &str) -> Result<Vec<u8>> {
        let mut data = vec![];
        self.access
            .open_read(p, self.generation())?
            .take(262145)
            .read_to_end(&mut data)?;
        ensure!(data.len() <= 262144, "{p} 超过 256 KiB");
        Ok(data)
    }
    fn write_json(&self, p: &str, v: &Value) -> Result<()> {
        let mut w = self
            .access
            .begin_write(p, self.generation(), WriteMode::CreateNew)?;
        serde_json::to_writer(&mut w, v)?;
        w.commit()?;
        Ok(())
    }
    fn zip(&self, path: &str, expected: Option<&str>) -> Result<(File, String)> {
        self.zip_inner(path, expected, true)
    }
    /// 已提交后的读回复核不再检查取消信号：取消不能打断对已发布内容的
    /// 核实，也不能把已提交操作变成待恢复。
    fn zip_settled(&self, path: &str, expected: Option<&str>) -> Result<(File, String)> {
        self.zip_inner(path, expected, false)
    }
    fn zip_inner(
        &self,
        path: &str,
        expected: Option<&str>,
        cancellable: bool,
    ) -> Result<(File, String)> {
        let mut reader = self.access.open_read(path, self.generation())?;
        ensure!(reader.metadata().size <= tree::MAX_BYTES, "ZIP 超过 8 GiB");
        let mut hash = Sha256::new();
        let mut scratch = tempfile::tempfile()?;
        let mut buf = [0; 65536];
        let mut total = 0;
        loop {
            if cancellable {
                self.check()?;
            }
            let n = reader.read(&mut buf)?;
            if n == 0 {
                break;
            }
            total += n as u64;
            ensure!(total <= tree::MAX_BYTES, "ZIP 超过 8 GiB");
            hash.update(&buf[..n]);
            scratch.write_all(&buf[..n])?;
        }
        ensure!(
            total == reader.metadata().size
                && self.stat(path)?.revision == reader.metadata().revision,
            "读取期间 ZIP 发生变化"
        );
        let sha = hex::encode(hash.finalize());
        ensure!(
            expected.is_none_or(|x| x.eq_ignore_ascii_case(&sha)),
            "存档 SHA-256 不符"
        );
        scratch.rewind()?;
        Ok((scratch, sha))
    }
}
