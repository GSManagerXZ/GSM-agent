use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use gsm_file_access::{Access, DirectoryBinding, Entry, EntryKind, WriteMode};
use gsm_plugin_sdk::{Action, Call, CallCode, CallError, Object, TaskContext, TaskErrorCode};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    io::{self, Read, Write},
    sync::Arc,
};
use tokio::sync::Semaphore;

pub const TASKS: &[&str] = &[
    "file.copy",
    "file.removeTree",
    "file.archive.create",
    "file.archive.extract",
    crate::directory::REMOVE,
    crate::instance::TASK,
    crate::saves::TASK,
    crate::clone::TASK,
    crate::clone::remote::EXPORT,
    crate::clone::remote::IMPORT,
];
const MAX_PAGE: usize = 128;
const MAX_TEXT: usize = 256 * 1024;
const MAX_PATH: usize = 4096;

type Reply = Result<Object, CallError>;

pub struct Manager {
    pub remote: crate::clone::remote::Cache,
    access: Access,
    pub(crate) quota: Option<Arc<crate::quota::Quota>>,
    node: uuid::Uuid,
    short: Arc<Semaphore>,
    bulk: Arc<Semaphore>,
    /// 目录克隆的独立并发闸门；与 bulk 分离，避免大目录克隆挤占常规任务。
    /// 宿主已按插件 ID 对任务做调度，此信号量只是插件内同时推进的克隆
    /// 任务上限，不参与也不影响跨插件的调度决策。
    clone_lane: Arc<Semaphore>,
    bridge_io: Arc<Semaphore>,
}

impl Manager {
    pub fn new(access: Access, node: uuid::Uuid) -> Self {
        Self {
            remote: Default::default(),
            access,
            quota: None,
            node,
            short: Arc::new(Semaphore::new(8)),
            bulk: Arc::new(Semaphore::new(1)),
            clone_lane: Arc::new(Semaphore::new(2)),
            bridge_io: Arc::new(Semaphore::new(8)),
        }
    }

    pub fn with_quota(mut self, quota: Arc<crate::quota::Quota>) -> Self {
        self.access = self.access.with_publication(quota.clone());
        self.quota = Some(quota);
        self
    }

    pub fn node(&self) -> uuid::Uuid {
        self.node
    }

    pub fn access(&self) -> &Access {
        &self.access
    }

    pub(crate) async fn bridge_short<T: Send + 'static>(
        &self,
        run: impl FnOnce() -> Result<T, CallError> + Send + 'static,
    ) -> Result<T, CallError> {
        blocking(self.short.clone(), run).await
    }

    pub(crate) fn bridge_io(&self) -> Result<tokio::sync::OwnedSemaphorePermit, CallError> {
        self.bridge_io
            .clone()
            .try_acquire_owned()
            .map_err(|_| CallError {
                code: CallCode::ResourceExhausted,
                message: "文件流并发已达上限".into(),
            })
    }

    pub(crate) async fn bridge_bulk(&self) -> Result<tokio::sync::OwnedSemaphorePermit, CallError> {
        self.bulk
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| unavailable("文件任务正在停止"))
    }

    /// 克隆任务独占的插件内并发许可（2 路），与 bulk 信号量互不影响；
    /// 跨插件调度由宿主按插件 ID 完成，这里仅约束本插件内的克隆并发。
    pub(crate) async fn clone_permit(
        &self,
    ) -> Result<tokio::sync::OwnedSemaphorePermit, CallError> {
        self.clone_lane
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| unavailable("文件任务正在停止"))
    }

    pub async fn handle(&self, call: Call, context: TaskContext) -> Reply {
        use crate::{directory, instance};
        if call.action.starts_with("file.cloneDirectory.") && call.action != crate::clone::SUBMIT {
            return crate::clone::remote::handle(self, call, context).await;
        }
        if matches!(
            call.action.as_str(),
            crate::saves::ACTION | crate::saves::TASK | crate::saves::CAPABILITIES
        ) {
            return crate::saves::handle(self, call, context).await;
        }
        if matches!(
            call.action.as_str(),
            instance::ACTION | instance::CAPABILITIES | instance::TASK
        ) {
            return instance::handle(self, call, context).await;
        }
        if matches!(
            call.action.as_str(),
            crate::clone::SUBMIT | crate::clone::TASK
        ) {
            return crate::clone::handle(self, call, context).await;
        }
        let access = self.access.clone();
        let node = self.node;
        match call.action.as_str() {
            directory::CAPABILITIES | directory::RESOLVE | directory::CREATE => {
                return blocking(self.short.clone(), move || {
                    directory::query(&access, node, &call.action, &call.input)
                })
                .await;
            }
            directory::REMOVE_SUBMIT => {
                directory::Remove::parse(node, &call.input)?;
                let snapshot = context
                    .tasks
                    .submit(directory::REMOVE, call.request_id, call.input)
                    .await
                    .map_err(submission_error)?;
                return Ok(response(json!({"taskId":snapshot.task_id})));
            }
            directory::REMOVE => {
                if !context.is_running_task() {
                    return Err(CallError::invalid(
                        "请用 file.removeBoundDirectory.submit 提交持久清理任务",
                    ));
                }
                let request = directory::Remove::parse(node, &call.input)?;
                let permit = self.bridge_bulk().await?;
                return join(tokio::task::spawn_blocking(move || {
                    let _permit = permit;
                    request.execute(&access)
                }))
                .await;
            }
            _ => (),
        }
        if let Some(task) = call
            .action
            .strip_suffix(".submit")
            .filter(|name| TASKS.contains(name))
        {
            let action = task.to_owned();
            let mut input = call.input;
            let job = Job::parse(&action, &input)?;
            let generation = blocking(self.short.clone(), move || {
                let generation = access.generation().map_err(fs_error)?;
                // 递归删除不能排队等待随后创建的同名路径。
                let identity = match job {
                    Job::Remove(ref path) => {
                        let entry = access
                            .recursive()
                            .stat(path, &generation)
                            .map_err(fs_error)?;
                        if entry.kind != EntryKind::Directory {
                            return Err(CallError::invalid("递归删除目标必须是目录"));
                        }
                        Some(entry.identity)
                    }
                    _ => None,
                };
                Ok((generation, identity))
            })
            .await?;
            input.insert("generation".into(), json!(generation.0));
            if let Some(identity) = generation.1 {
                input.insert("identity".into(), json!(identity));
            }
            let snapshot = context
                .tasks
                .submit(action, call.request_id, input)
                .await
                .map_err(submission_error)?;
            return Ok(response(json!({"taskId": snapshot.task_id})));
        }
        if TASKS.contains(&call.action.as_str()) {
            if !context.is_running_task() {
                return Err(CallError::invalid("请使用对应 .submit 动作提交持久任务"));
            }
            let job = Job::parse(&call.action, &call.input)?;
            let generation = required(&call.input, "generation", 256)?.to_owned();
            let identity = if matches!(job, Job::Remove(_)) {
                Some(required(&call.input, "identity", 256)?.to_owned())
            } else {
                None
            };
            // 长操作的 blocking 工作始终由已领取的宿主任务持有。
            let permit = self
                .bulk
                .clone()
                .acquire_owned()
                .await
                .map_err(|_| unavailable("文件任务正在停止"))?;
            return join(tokio::task::spawn_blocking(move || {
                let _permit = permit;
                let access = access.recursive();
                if access.generation().map_err(fs_error)? != generation {
                    return Err(unavailable("文件管理授权代次已变更；未执行旧任务"));
                }
                match job {
                    Job::Copy(source, target) => {
                        crate::tree::copy(&access, &generation, &source, &target)
                    }
                    Job::Remove(path) => crate::tree::remove(
                        &access,
                        &generation,
                        &path,
                        identity.as_deref().unwrap_or_default(),
                    ),
                    Job::ArchiveCreate(source, target, format) => {
                        crate::archive::create(&access, &generation, &source, &target, format)
                    }
                    Job::ArchiveExtract(source, target, format) => {
                        crate::archive::extract(&access, &generation, &source, &target, format)
                    }
                }
            }))
            .await;
        }
        blocking(self.short.clone(), move || {
            invoke(&access, &call.action, &call.input)
        })
        .await
    }
}

async fn blocking<T: Send + 'static>(
    lane: Arc<Semaphore>,
    run: impl FnOnce() -> Result<T, CallError> + Send + 'static,
) -> Result<T, CallError> {
    let permit = lane.try_acquire_owned().map_err(|_| CallError {
        code: CallCode::ResourceExhausted,
        message: "文件管理请求过多，请稍后查询".into(),
    })?;
    join(tokio::task::spawn_blocking(move || {
        let _permit = permit;
        run()
    }))
    .await
}

pub(crate) async fn join<T>(
    handle: tokio::task::JoinHandle<Result<T, CallError>>,
) -> Result<T, CallError> {
    handle.await.map_err(|_| CallError {
        code: CallCode::OutcomeUnknown,
        message: "文件处理已异常停止，无法确认结果".into(),
    })?
}

fn invoke(access: &Access, action: &str, input: &Object) -> Reply {
    invoke_at(
        access,
        action,
        input,
        &access.generation().map_err(fs_error)?,
        false,
    )
}

pub(crate) fn invoke_at(
    access: &Access,
    action: &str,
    input: &Object,
    generation: &str,
    internal: bool,
) -> Reply {
    invoke_with_scope(access, action, input, generation, internal, None)
}

pub(crate) fn invoke_with_scope(
    access: &Access,
    action: &str,
    input: &Object,
    generation: &str,
    internal: bool,
    scope: Option<&DirectoryBinding>,
) -> Reply {
    let cursor_generation = scope.map_or_else(
        || generation.into(),
        |scope| {
            URL_SAFE_NO_PAD.encode(Sha256::digest(
                serde_json::to_vec(scope).expect("binding is serializable"),
            ))
        },
    );
    if action == "file.list" {
        let req: List = parse(input)?;
        let path = match req.path {
            Some(ref p) if scope.is_some() => p,
            Some(ref p) => valid_path(p)?,
            None if cfg!(target_os = "linux") => "/",
            None => return Err(CallError::invalid("Windows 需要指定绝对目录路径")),
        };
        let limit = page_limit(req.limit.as_ref())?;
        let dir = access.stat(path, &generation).map_err(fs_error)?;
        if dir.kind != EntryKind::Directory {
            return Err(CallError::invalid("分页目标不是目录"));
        }
        let cursor = req.cursor.as_deref().map(decode_cursor).transpose()?;
        if let Some(ref cursor) = cursor
            && (cursor.generation != cursor_generation
                || cursor.path != path
                || cursor.revision != dir.revision)
        {
            return Err(CallError::invalid("目录或授权已变化，请从第一页重新读取"));
        }
        let entries = access
            .list(
                path,
                &generation,
                cursor.as_ref().map(|c| c.after.as_str()),
                limit + 1,
            )
            .map_err(fs_error)?;
        let current = access.stat(path, &generation).map_err(fs_error)?;
        if current.revision != dir.revision {
            return Err(CallError::invalid(
                "目录分页期间发生变化，请从第一页重新读取",
            ));
        }
        let mut out = response(
            json!({"entries": entries.iter().take(limit).map(|e| output_entry(e, &crate::tree::join(access, path, &e.name), internal)).collect::<Vec<_>>(), "generation":generation}),
        );
        if entries.len() > limit {
            let cursor = Cursor {
                generation: cursor_generation,
                path: path.into(),
                revision: dir.revision,
                after: entries[limit - 1].name.clone(),
            };
            out.insert(
                "nextCursor".into(),
                json!(URL_SAFE_NO_PAD.encode(
                    serde_json::to_vec(&cursor).map_err(|_| CallError::invalid("无法编码游标"))?
                )),
            );
        }
        return Ok(out);
    }
    if action == "file.move" {
        let req: Pair = parse(input)?;
        access
            .rename(
                valid_path(&req.source)?,
                valid_path(&req.target)?,
                &generation,
            )
            .map_err(fs_error)?;
        return Ok(Object::new());
    }
    let path = required(input, "path", MAX_PATH)?;
    let path = if scope.is_some() {
        path
    } else {
        valid_path(path)?
    };
    match action {
        "file.stat" => Ok(response(output_entry(
            &access.stat(path, &generation).map_err(fs_error)?,
            path,
            internal,
        ))),
        "file.create" => {
            match required(input, "kind", 16)? {
                "file" => {
                    access
                        .begin_write(path, &generation, WriteMode::CreateNew)
                        .map_err(fs_error)?
                        .commit()
                        .map_err(fs_error)?;
                }
                "directory" => access.mkdir(path, &generation).map_err(fs_error)?,
                _ => return Err(CallError::invalid("kind 必须为 file 或 directory")),
            }
            Ok(Object::new())
        }
        "file.delete" => {
            let target = access.stat(path, &generation).map_err(fs_error)?;
            access
                .delete(path, &generation, target.kind == EntryKind::Directory)
                .map_err(fs_error)?;
            Ok(Object::new())
        }
        "file.readText" => {
            let mut reader = access.open_read(path, &generation).map_err(fs_error)?;
            if reader.metadata().size > MAX_TEXT as u64 {
                return Err(too_large());
            }
            let revision = reader.metadata().revision.clone();
            let mut bytes = Vec::new();
            (&mut reader)
                .take((MAX_TEXT + 1) as u64)
                .read_to_end(&mut bytes)
                .map_err(fs_error)?;
            if bytes.len() > MAX_TEXT {
                return Err(too_large());
            }
            let text = String::from_utf8(bytes)
                .map_err(|_| CallError::invalid("文件不是有效 UTF-8 文本"))?;
            if access.stat(path, &generation).map_err(fs_error)?.revision != revision {
                return Err(CallError::invalid("读取期间文件已变化，请重新读取"));
            }
            Ok(response(json!({"text":text,"revision":revision})))
        }
        "file.writeText" => {
            let revision = required(input, "revision", 256)?;
            let text = input
                .get("text")
                .and_then(Value::as_str)
                .ok_or_else(|| CallError::invalid("text 必须是字符串"))?;
            if text.len() > MAX_TEXT {
                return Err(too_large());
            }
            let mut writer = access
                .begin_write(path, &generation, WriteMode::IfRevision(revision.into()))
                .map_err(fs_error)?;
            if let Err(error) = writer.write_all(text.as_bytes()) {
                let _ = writer.abort();
                return Err(fs_error(error));
            }
            let committed = writer.commit().map_err(fs_error)?;
            Ok(response(json!({"revision":committed.revision})))
        }
        _ => Err(CallError::unknown_action()),
    }
}

fn too_large() -> CallError {
    CallError {
        code: CallCode::ResourceExhausted,
        message: "文本编辑上限为 256 KiB，请使用文件传输".into(),
    }
}

#[derive(Deserialize)]
struct List {
    path: Option<String>,
    limit: Option<Value>,
    cursor: Option<String>,
}

fn page_limit(value: Option<&Value>) -> Result<usize, CallError> {
    let Some(value) = value else {
        return Ok(64);
    };
    // Protobuf Struct 把整数也编码成双精度数，只接受此处可精确表示的整数。
    value
        .as_f64()
        .filter(|n| *n >= 1.0 && *n <= MAX_PAGE as f64 && n.fract() == 0.0)
        .map(|n| n as usize)
        .ok_or_else(|| CallError::invalid("分页条数必须为 1 至 128 的整数"))
}

#[cfg(test)]
#[test]
fn page_limit_accepts_integral_struct_numbers_only() {
    assert_eq!(page_limit(Some(&json!(1.0))).ok(), Some(1));
    assert_eq!(page_limit(Some(&json!(128))).ok(), Some(128));
    for invalid in [json!(1.5), json!(129.0), json!(0), json!("1")] {
        assert!(page_limit(Some(&invalid)).is_err());
    }
}
#[derive(Deserialize)]
struct Pair {
    source: String,
    target: String,
}
#[derive(Serialize, Deserialize)]
struct Cursor {
    generation: String,
    path: String,
    revision: String,
    after: String,
}

fn decode_cursor(value: &str) -> Result<Cursor, CallError> {
    if value.len() > 16 * 1024 {
        return Err(CallError::invalid("游标过长"));
    }
    let bytes = URL_SAFE_NO_PAD
        .decode(value)
        .map_err(|_| CallError::invalid("目录游标无效"))?;
    let cursor: Cursor =
        serde_json::from_slice(&bytes).map_err(|_| CallError::invalid("目录游标无效"))?;
    if cursor.after.is_empty() || cursor.after.len() > MAX_PATH || cursor.after.contains('\0') {
        return Err(CallError::invalid("目录游标无效"));
    }
    Ok(cursor)
}

pub(crate) fn valid_path(path: &str) -> Result<&str, CallError> {
    if path.is_empty()
        || path.len() > MAX_PATH
        || path.contains('\0')
        || !std::path::Path::new(path).is_absolute()
    {
        return Err(CallError::invalid(
            "路径必须是可表示的绝对路径且不超过 4096 字节",
        ));
    }
    Ok(path)
}

fn output_entry(entry: &Entry, path: &str, internal: bool) -> Value {
    if internal {
        serde_json::to_value(crate::bridge::entry(entry, path)).expect("file entry is serializable")
    } else {
        self::entry(entry, path)
    }
}

fn entry(entry: &Entry, path: &str) -> Value {
    let mut out = json!({"name":entry.name,"path":path,"kind":match entry.kind { EntryKind::File => "file", EntryKind::Directory => "directory", EntryKind::Other => "other" },"size":entry.size.to_string(),"revision":entry.revision});
    if let Some(dt) = entry
        .modified_ms
        .and_then(chrono::DateTime::from_timestamp_millis)
    {
        out["modifiedAt"] = json!(dt.to_rfc3339());
    }
    out
}

pub(crate) fn required<'a>(
    input: &'a Object,
    field: &str,
    max: usize,
) -> Result<&'a str, CallError> {
    input
        .get(field)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty() && s.len() <= max && !s.contains('\0'))
        .ok_or_else(|| CallError::invalid(format!("{field} 缺失或格式不正确")))
}

fn parse<T: DeserializeOwned>(input: &Object) -> Result<T, CallError> {
    serde_json::from_value(Value::Object(input.clone()))
        .map_err(|error| CallError::invalid(format!("动作参数无效：{error}")))
}

use crate::archive::Format;
enum Job {
    Copy(String, String),
    Remove(String),
    ArchiveCreate(String, String, Format),
    ArchiveExtract(String, String, Format),
}
impl Job {
    fn parse(action: &str, input: &Object) -> Result<Self, CallError> {
        if action == "file.removeTree" {
            if input.get("confirm").and_then(Value::as_bool) != Some(true) {
                return Err(CallError::invalid("递归删除必须显式 confirm=true"));
            }
            return Ok(Self::Remove(
                valid_path(required(input, "path", MAX_PATH)?)?.into(),
            ));
        }
        let req: Pair = parse(input)?;
        valid_path(&req.source)?;
        valid_path(&req.target)?;
        match action {
            "file.copy" => Ok(Self::Copy(req.source, req.target)),
            "file.archive.create" => Ok(Self::ArchiveCreate(
                req.source,
                req.target,
                Format::select(input.get("format"), None)?,
            )),
            "file.archive.extract" => {
                let format = Format::select(input.get("format"), Some(&req.source))?;
                Ok(Self::ArchiveExtract(req.source, req.target, format))
            }
            _ => Err(CallError::unknown_action()),
        }
    }
}

pub fn fs_error(error: io::Error) -> CallError {
    let (code, reason) = match error.kind() {
        io::ErrorKind::NotFound => (CallCode::NotFound, "目标不存在"),
        io::ErrorKind::AlreadyExists => (CallCode::InvalidArgument, "目标已存在，不会覆盖"),
        io::ErrorKind::PermissionDenied => (CallCode::InvalidArgument, "系统或文件执行器拒绝访问"),
        io::ErrorKind::InvalidData => (CallCode::InvalidArgument, "文件版本冲突或数据无效"),
        io::ErrorKind::InvalidInput
        | io::ErrorKind::DirectoryNotEmpty
        | io::ErrorKind::CrossesDevices => (CallCode::InvalidArgument, "路径、操作或目标状态无效"),
        io::ErrorKind::StorageFull
        | io::ErrorKind::FileTooLarge
        | io::ErrorKind::OutOfMemory
        | io::ErrorKind::QuotaExceeded => (
            CallCode::ResourceExhausted,
            "文件操作超出资源预算或磁盘空间不足",
        ),
        io::ErrorKind::ConnectionAborted => (
            CallCode::OutcomeUnknown,
            "文件执行器断开，结果未知，请核对后再操作",
        ),
        io::ErrorKind::ConnectionRefused
        | io::ErrorKind::NotConnected
        | io::ErrorKind::Unsupported
        | io::ErrorKind::TimedOut => (CallCode::Unavailable, "文件访问不可用"),
        _ => (CallCode::Internal, "文件操作失败"),
    };
    CallError {
        code,
        message: format!("{reason}：{error}"),
    }
}

pub(crate) fn submission_error(e: gsm_plugin_sdk::TaskError) -> CallError {
    CallError {
        code: match e.code {
            TaskErrorCode::Unavailable => CallCode::Unavailable,
            TaskErrorCode::ResourceExhausted => CallCode::ResourceExhausted,
            TaskErrorCode::InvalidArgument
            | TaskErrorCode::Conflict
            | TaskErrorCode::FailedPrecondition => CallCode::InvalidArgument,
            TaskErrorCode::NotFound => CallCode::NotFound,
            TaskErrorCode::Internal => CallCode::Internal,
        },
        message: e.message,
    }
}

pub(crate) fn unavailable(reason: &str) -> CallError {
    CallError {
        code: CallCode::Unavailable,
        message: reason.into(),
    }
}

pub fn response(value: Value) -> Object {
    match value {
        Value::Object(obj) => obj,
        _ => unreachable!(),
    }
}

pub fn action(name: &str, fields: &[(&str, &str)], required: &[&str], output: Value) -> Action {
    let properties = fields
        .iter()
        .map(|(key, ty)| ((*key).to_owned(), json!({"type":ty})))
        .collect::<Object>();
    Action {
        name: name.into(),
        input_schema: response(
            json!({"type":"object","properties":properties,"required":required}),
        ),
        output_schema: response(json!({"type":"object","properties":output})),
    }
}

pub fn actions() -> Vec<Action> {
    let path = [("path", "string")];
    let pair = [("source", "string"), ("target", "string")];
    let archive = [
        ("source", "string"),
        ("target", "string"),
        ("format", "string"),
    ];
    let remove = [("path", "string"), ("confirm", "boolean")];
    let mut actions = vec![
        action(
            "file.list",
            &[
                ("path", "string"),
                ("limit", "integer"),
                ("cursor", "string"),
            ],
            &[],
            json!({"entries":{"type":"array"},"nextCursor":{"type":"string"},"generation":{"type":"string"}}),
        ),
        action(
            "file.stat",
            &path,
            &["path"],
            json!({"name":{"type":"string"},"path":{"type":"string"},"kind":{"type":"string"},"size":{"type":"string"},"revision":{"type":"string"},"modifiedAt":{"type":"string"}}),
        ),
        action(
            "file.create",
            &[("path", "string"), ("kind", "string")],
            &["path", "kind"],
            json!({}),
        ),
        action("file.move", &pair, &["source", "target"], json!({})),
        action("file.delete", &path, &["path"], json!({})),
        action(
            "file.readText",
            &path,
            &["path"],
            json!({"text":{"type":"string"},"revision":{"type":"string"}}),
        ),
        action(
            "file.writeText",
            &[
                ("path", "string"),
                ("text", "string"),
                ("revision", "string"),
            ],
            &["path", "text", "revision"],
            json!({"revision":{"type":"string"}}),
        ),
    ];
    for (name, fields, required) in [
        (TASKS[0], pair.as_slice(), ["source", "target"].as_slice()),
        (TASKS[1], remove.as_slice(), ["path", "confirm"].as_slice()),
        (
            TASKS[2],
            archive.as_slice(),
            ["source", "target"].as_slice(),
        ),
        (
            TASKS[3],
            archive.as_slice(),
            ["source", "target"].as_slice(),
        ),
    ] {
        actions.push(action(
            &format!("{name}.submit"),
            fields,
            required,
            json!({"taskId":{"type":"string"}}),
        ));
        let mut task_fields = fields.to_vec();
        let mut task_required = required.to_vec();
        task_fields.push(("generation", "string"));
        task_required.push("generation");
        if name == "file.removeTree" {
            task_fields.push(("identity", "string"));
            task_required.push("identity");
        }
        actions.push(action(name, &task_fields, &task_required, json!({})));
    }
    actions.extend(crate::directory::actions());
    actions.extend(crate::clone::actions());
    actions.extend(crate::clone::remote::actions());
    actions.extend(crate::instance::actions());
    actions.extend(crate::saves::actions());
    actions
}
