mod archive;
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
    fs::File,
    io::{self, Read, Seek, Write},
    path::{Path, PathBuf},
};
use uuid::Uuid;

pub(crate) const ACTION: &str = "file.instanceSave";
pub(crate) const TASK: &str = "file.instanceSave.task";
pub(crate) const CAPABILITIES: &str = "file.instanceSaveCapabilities";
const ROOT: &str = ".gsm-mc-saves";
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
    ] {
        fields.push((name, "string"));
    }
    let required = ["scope", "operation", "edition", "layoutHint"];
    vec![
        action(
            ACTION,
            &fields,
            &required,
            json!({"taskId":{"type":"string"},"levelName":{"type":"string"},"levelSource":{"type":"string"},"levelProblem":{"type":"string"},"propertiesRevision":{"type":"string"},"targetExists":{"type":"boolean"},"targetBytes":{"type":"integer"},"targetRoles":{"type":"array"},"library":{"type":"object"},"items":{"type":"array"},"pendingOps":{"type":"array"}}),
        ),
        action(TASK, &fields, &required, json!({})),
        action(
            CAPABILITIES,
            &[],
            &[],
            json!({"version":{"type":"integer"},"operations":{"type":"array"},"limits":{"type":"object"},"linuxIdentityPublish":{"type":"boolean"}}),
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
    #[serde(default)]
    name: String,
    #[serde(default)]
    note: String,
    #[serde(default)]
    source: String,
}
impl Request {
    fn bedrock(&self) -> bool {
        self.edition == "bedrock"
    }
    fn validate(&self) -> Result<()> {
        ce(instance::check_binding(&self.scope))?;
        ensure!(
            matches!(
                (self.edition.as_str(), self.layout_hint.as_str()),
                ("java", "single" | "split") | ("bedrock", "bedrock")
            ),
            "版别与布局不匹配"
        );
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
fn ce<T>(r: Result<T, CallError>) -> Result<T> {
    r.map_err(|e| anyhow::anyhow!(e.message))
}
fn error(e: anyhow::Error) -> CallError {
    CallError::invalid(format!("存档操作失败：{e:#}"))
}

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
        return manager.bridge_short(move||{
            let generation=access.generation().map_err(fs_error)?;
            let linux=access.identity_publish_available(&generation).map_err(fs_error)?;
            Ok(response(json!({"version":if cfg!(windows)||linux{1}else{0},"operations":OPS,"limits":{"maxBytes":tree::MAX_BYTES,"maxEntries":tree::MAX_ITEMS,"maxDepth":tree::MAX_DEPTH},"linuxIdentityPublish":linux})))
        }).await;
    }
    let req: Request = serde_json::from_value(Value::Object(call.input.clone()))
        .map_err(|e| CallError::invalid(e.to_string()))?;
    req.validate().map_err(error)?;
    let state = PathBuf::from(
        std::env::var_os("GSM_NODE_STATE_DIRECTORY")
            .ok_or_else(|| CallError::invalid("缺少节点状态目录"))?,
    )
    .join("file-manager")
    .join("mc-saves");
    let work = Path::new(&req.scope.host_path);
    if work.starts_with(&state) || state.starts_with(work) {
        return Err(CallError::invalid("工作目录与插件私有日志重叠"));
    }
    let state = state.join(hex::encode(Sha256::digest(
        serde_json::to_vec(&req.scope.proof).unwrap(),
    )));
    if call.action == TASK {
        if !context.is_running_task() || req.operation == "inspect" {
            return Err(CallError::invalid("请通过 file.instanceSave 提交写操作"));
        }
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
            fs.execute().map(response).map_err(error)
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
        ensure!(
            !self
                .context
                .is_some_and(TaskContext::is_cancellation_requested),
            "存档任务已取消"
        );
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
            self.access.mkdir(p, self.generation())?;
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
        let mut reader = self.access.open_read(path, self.generation())?;
        ensure!(reader.metadata().size <= tree::MAX_BYTES, "ZIP 超过 8 GiB");
        let mut hash = Sha256::new();
        let mut scratch = tempfile::tempfile()?;
        let mut buf = [0; 65536];
        let mut total = 0;
        loop {
            self.check()?;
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
