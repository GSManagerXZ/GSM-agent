//! 仅实例动作使用已绑定的相对文件视图，旧动作不会进入此作用域。
mod batch;
use crate::{
    archive::{self, Format},
    management::{
        Manager, action, fs_error, invoke_with_scope, join, response, submission_error, valid_path,
    },
    tree,
};
use gsm_file_access::{Access, DirectoryBinding, EntryKind};
use gsm_plugin_sdk::{Action, Call, CallError, Object, TaskContext};
use serde::Deserialize;
use serde_json::{Value, json};
use std::io;

pub(crate) const ACTION: &str = "file.instance";
pub(crate) const CAPABILITIES: &str = "file.instanceCapabilities";
pub(crate) const TASK: &str = "file.instance.task";
pub const TRANSFER_PREFIX: &str = "./gsm-instance-v1:";
pub const REVOKE: &str = "file.instanceTransferRevoke";
pub const RENEW: &str = "file.instanceTransferRenew";

pub fn relative_path(path: &str, allow_root: bool) -> io::Result<()> {
    if allow_root && path.is_empty() {
        return Ok(());
    }
    if path.len() > 4096
        || path.contains('\0')
        || path.split('/').any(|part| {
            part.is_empty()
                || matches!(part, "." | "..")
                || (cfg!(windows) && part.contains(['\\', ':']))
        })
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "文件路径必须为有效的实例相对路径",
        ));
    }
    Ok(())
}

pub(crate) fn check_binding(scope: &DirectoryBinding) -> Result<(), CallError> {
    valid_path(&scope.file_path)?;
    valid_path(&scope.host_path)?;
    if scope.generation.len() > 128
        || scope.generation.is_empty()
        || scope.proof.identity.len() > 256
        || scope.proof.identity.is_empty()
        || scope
            .proof
            .birth
            .as_ref()
            .is_none_or(|birth| birth.is_empty() || birth.len() > 128)
    {
        return Err(CallError::invalid("缺少有效的实例工作目录证明和授权代次"));
    }
    Ok(())
}

pub fn open(access: &Access, scope: &DirectoryBinding) -> io::Result<Access> {
    check_binding(scope).map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e.message))?;
    access.instance(scope)
}

/// 嵌套实例也可能有独立的备份库。Windows 真实短名和别名由实例句柄逐段核对。
pub fn ordinary_path(path: &str) -> io::Result<()> {
    if path.split('/').any(backup_name) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "实例文件操作不能访问受管备份库，请使用备份管理入口",
        ));
    }
    Ok(())
}

pub(crate) fn backup_name(name: &str) -> bool {
    name.trim_end_matches([' ', '.'])
        .eq_ignore_ascii_case(crate::saves::BACKUPS)
}

#[derive(Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
enum Op {
    List,
    ReadText,
    WriteText,
    Create,
    Move,
    Copy,
    Delete,
    Archive,
    Extract,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Input {
    scope: DirectoryBinding,
    operation: Op,
    path: String,
    target: Option<String>,
    kind: Option<String>,
    text: Option<String>,
    revision: Option<String>,
    limit: Option<Value>,
    cursor: Option<String>,
    format: Option<Value>,
}

impl Input {
    fn decode(input: &Object) -> Result<Self, CallError> {
        let req: Self = serde_json::from_value(Value::Object(input.clone()))
            .map_err(|e| CallError::invalid(format!("实例文件参数无效：{e}")))?;
        check_binding(&req.scope)?;
        relative_path(&req.path, req.operation == Op::List).map_err(fs_error)?;
        ordinary_path(&req.path).map_err(fs_error)?;
        let pair = matches!(
            req.operation,
            Op::Move | Op::Copy | Op::Archive | Op::Extract
        );
        if let Some(target) = &req.target {
            relative_path(target, req.operation == Op::Extract).map_err(fs_error)?;
            ordinary_path(target).map_err(fs_error)?;
            if target == &req.path {
                return Err(CallError::invalid("源和目标不能相同"));
            }
        }
        if pair != req.target.is_some()
            || (req.operation != Op::List && (req.cursor.is_some() || req.limit.is_some()))
            || (!matches!(req.operation, Op::Archive | Op::Extract) && req.format.is_some())
            || (req.operation != Op::WriteText && (req.text.is_some() || req.revision.is_some()))
            || (!matches!(req.operation, Op::Create | Op::Delete) && req.kind.is_some())
            || (req.operation == Op::Create && req.kind.is_none())
            || req
                .kind
                .as_deref()
                .is_some_and(|v| !matches!(v, "file" | "directory"))
        {
            return Err(CallError::invalid("实例文件动作与参数不匹配"));
        }
        if matches!(req.operation, Op::Archive | Op::Extract) {
            req.format()?;
        }
        Ok(req)
    }

    fn format(&self) -> Result<Format, CallError> {
        Format::select(
            self.format.as_ref(),
            (self.operation == Op::Extract).then_some(&self.path),
        )
    }

    fn blocking(&self) -> bool {
        matches!(self.operation, Op::Copy | Op::Archive | Op::Extract)
    }

    fn execute(&self, access: &Access, identity: &str) -> Result<Object, CallError> {
        let access = open(access, &self.scope).map_err(fs_error)?;
        let generation = &self.scope.generation;
        let current = access.stat(&self.path, generation).map_err(fs_error)?;
        if current.identity != identity
            || (self.operation == Op::Delete && current.kind != EntryKind::Directory)
        {
            return Err(CallError::invalid("排队期间源对象已变化，未执行文件任务"));
        }
        let target = self.target.as_deref().unwrap_or_default();
        match self.operation {
            Op::Move if current.kind == EntryKind::Directory => {
                let proof = access
                    .instance_proof(&self.path, generation)
                    .map_err(fs_error)?;
                if proof.identity != identity {
                    return Err(CallError::invalid("排队期间移动目录已变化，请重新选择"));
                }
                tree::snapshot(&access, generation, &self.path, false)?;
                access
                    .move_directory(&self.path, target, generation, &proof)
                    .map_err(fs_error)?;
                Ok(Object::new())
            }
            Op::Copy => tree::copy(&access, generation, &self.path, target),
            Op::Delete => tree::remove(&access, generation, &self.path, identity),
            Op::Archive => archive::create(&access, generation, &self.path, target, self.format()?),
            Op::Extract => {
                archive::extract(&access, generation, &self.path, target, self.format()?)
            }
            _ => Err(CallError::invalid("此动作不接受持久文件任务")),
        }
    }

    fn short(&self, access: &Access) -> Result<Option<String>, CallError> {
        let access = open(access, &self.scope).map_err(fs_error)?;
        let generation = &self.scope.generation;
        if self.blocking() || self.operation == Op::Delete {
            let item = access.stat(&self.path, generation).map_err(fs_error)?;
            if self.operation == Op::Delete {
                let directory = item.kind == EntryKind::Directory;
                if self
                    .kind
                    .as_deref()
                    .is_some_and(|k| (k == "directory") != directory)
                {
                    return Err(CallError::invalid("删除对象的类型已变化"));
                }
                if !directory {
                    access
                        .delete_if(&self.path, generation, false, &item.identity)
                        .map_err(fs_error)?;
                    return Ok(None);
                }
            }
            return Ok(Some(item.identity));
        }
        if self.operation == Op::Move {
            let source = access.stat(&self.path, generation).map_err(fs_error)?;
            // 目录需要在持久任务中遍历，不能在同步 RPC 中扫描整棵树。
            if source.kind == EntryKind::Directory {
                return Ok(Some(source.identity));
            }
            access
                .rename(&self.path, self.target.as_deref().unwrap(), generation)
                .map_err(fs_error)?;
            return Ok(None);
        }
        Err(CallError::unknown_action())
    }
}

pub(crate) async fn handle(
    manager: &Manager,
    call: Call,
    context: TaskContext,
) -> Result<Object, CallError> {
    let access = manager.access().clone();
    if call.action == CAPABILITIES {
        if !call.input.is_empty() {
            return Err(CallError::invalid("实例文件能力查询不接受参数"));
        }
        let node = manager.node();
        return manager.bridge_short(move || {
            let (generation, available, batch) = access.instance_capabilities().map_err(fs_error)?;
            let mut result = response(json!({"version": if available { 1 } else { 0 }, "nodeId":node, "os":std::env::consts::OS, "generation":generation}));
            if batch {
                result.insert("batchVersion".into(), json!(1));
            }
            Ok(result)
        }).await;
    }
    if call.input.get("operation").and_then(Value::as_str) == Some("batch") {
        return batch::handle(manager, call, context).await;
    }
    if call.action == TASK {
        if !context.is_running_task() {
            return Err(CallError::invalid("请用 file.instance 提交持久文件任务"));
        }
        let mut input = call.input;
        let identity = input
            .remove("sourceIdentity")
            .and_then(|i| i.as_str().map(str::to_owned))
            .filter(|v| !v.is_empty() && v.len() <= 256)
            .ok_or_else(|| CallError::invalid("持久任务缺少原源对象身份"))?;
        let request = Input::decode(&input)?;
        let permit = manager.bridge_bulk().await?;
        return join(tokio::task::spawn_blocking(move || {
            let _permit = permit;
            request.execute(&access, &identity)
        }))
        .await;
    }
    let mut input = call.input;
    let request = Input::decode(&input)?;
    let name = match request.operation {
        Op::List => Some("file.list"),
        Op::ReadText => Some("file.readText"),
        Op::WriteText => Some("file.writeText"),
        Op::Create => Some("file.create"),
        _ => None,
    };
    if let Some(name) = name {
        return manager
            .bridge_short(move || {
                let bound = open(&access, &request.scope).map_err(fs_error)?;
                let mut out = invoke_with_scope(
                    &bound,
                    name,
                    &input,
                    &request.scope.generation,
                    false,
                    Some(&request.scope),
                )?;
                out.remove("generation");
                Ok(out)
            })
            .await;
    }
    let source = manager.bridge_short(move || request.short(&access)).await?;
    if let Some(identity) = source {
        input.insert("sourceIdentity".into(), json!(identity));
        let snapshot = context
            .tasks
            .submit(TASK, call.request_id, input)
            .await
            .map_err(submission_error)?;
        Ok(response(json!({"taskId": snapshot.task_id})))
    } else {
        Ok(Object::new())
    }
}

pub(crate) fn actions() -> Vec<Action> {
    let fields = [
        ("scope", "object"),
        ("operation", "string"),
        ("path", "string"),
        ("target", "string"),
        ("kind", "string"),
        ("text", "string"),
        ("revision", "string"),
        ("cursor", "string"),
        ("format", "string"),
        ("limit", "integer"),
        ("action", "string"),
        ("items", "array"),
        ("preview", "boolean"),
        ("decisions", "array"),
    ];
    let mut task_fields = fields.to_vec();
    task_fields.push(("sourceIdentity", "string"));
    task_fields.push(("sourceRevisions", "array"));
    vec![
        action(
            ACTION,
            &fields,
            &["scope", "operation"],
            json!({"taskId":{"type":"string"}, "entries":{"type":"array"}, "nextCursor":{"type":"string"}, "text":{"type":"string"}, "revision":{"type":"string"}}),
        ),
        action(
            CAPABILITIES,
            &[],
            &[],
            json!({"version":{"type":"integer"},"batchVersion":{"type":"integer"},"nodeId":{"type":"string"},"os":{"type":"string"},"generation":{"type":"string"}}),
        ),
        action(
            TASK,
            &task_fields,
            &["scope", "operation"],
            json!({"results":{"type":"array"},"conflicts":{"type":"array"}}),
        ),
        action(
            REVOKE,
            &[("transferId", "string")],
            &["transferId"],
            json!({}),
        ),
        action(
            RENEW,
            &[("transferId", "string")],
            &["transferId"],
            json!({}),
        ),
    ]
}
