use crate::management::{Manager, fs_error, invoke_at, response, valid_path};
use gsm_file_access::{Access, CHUNK_SIZE, EntryKind, WriteMode};
use gsm_file_sdk::wire::{
    Cancel, CopyParams, Entry, EntryKind as WireKind, Generation, MoveParams, PageTail, PathParams,
    ReadParams, RemoveTreeParams, WriteCommit, WriteDisposition, WriteParams, WriteReady,
};
use gsm_plugin_sdk::{BridgeError, BridgeMessage, BridgeStream, CallCode, CallError, Object};
use serde::{Serialize, de::DeserializeOwned};
use serde_json::Value;
use std::{
    io::{Read, Write},
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};

const IDLE: Duration = Duration::from_secs(60);
type Result<T> = std::result::Result<T, BridgeError>;

pub async fn serve(
    manager: &Manager,
    operation: &str,
    params: Object,
    mut stream: BridgeStream,
) -> Result<()> {
    match operation {
        "read" => read(manager, parse(params)?, &mut stream).await,
        "write" => write(manager, parse(params)?, &mut stream).await,
        "copy" | "removeTree" => tree(manager, operation, params, &mut stream).await,
        _ => short(manager, operation, params, &mut stream).await,
    }
}

async fn short(
    manager: &Manager,
    operation: &str,
    mut params: Object,
    stream: &mut BridgeStream,
) -> Result<()> {
    let access = manager.access().clone();
    if operation == "generation" {
        if !params.is_empty() {
            return Err(invalid("授权代次查询不接收参数"));
        }
        let generation = manager
            .bridge_short(move || access.generation().map_err(fs_error))
            .await
            .map_err(call_error)?;
        return send(stream, Generation { generation }).await;
    }
    let action = match operation {
        "list" => "file.list",
        "stat" => {
            let _: PathParams = parse(params.clone())?;
            "file.stat"
        }
        "createDir" => {
            let _: PathParams = parse(params.clone())?;
            params.insert("kind".into(), Value::String("directory".into()));
            "file.create"
        }
        "move" => {
            let _: MoveParams = parse(params.clone())?;
            "file.move"
        }
        "delete" => {
            let _: PathParams = parse(params.clone())?;
            "file.delete"
        }
        _ => return Err(invalid("不支持的文件桥接操作")),
    };
    let mut result = manager
        .bridge_short(move || {
            let generation = access.generation().map_err(fs_error)?;
            invoke_at(&access, action, &params, &generation, true)
        })
        .await
        .map_err(call_error)?;
    if operation == "list" {
        let Some(Value::Array(entries)) = result.remove("entries") else {
            return Err(BridgeError::new("internal", "文件分页没有返回条目"));
        };
        for entry in entries {
            send(stream, response(entry)).await?;
        }
        let tail: PageTail = parse(result)?;
        send(stream, tail).await?;
    } else if operation == "stat" {
        send(stream, result).await?;
    }
    Ok(())
}

async fn read(manager: &Manager, params: ReadParams, stream: &mut BridgeStream) -> Result<()> {
    let _permit = manager.bridge_io().map_err(call_error)?;
    let access = manager.access().clone();
    let ReadParams { path, generation } = params;
    validate_scope(&path, &generation)?;
    let (mut reader, meta) = run({
        let (access, path, generation) = (access.clone(), path.clone(), generation.clone());
        move || {
            check_generation(&access, &generation)?;
            let reader = access.open_read(&path, &generation).map_err(fs_error)?;
            let meta = entry(reader.metadata(), &path);
            Ok((reader, meta))
        }
    })
    .await?;
    let mut remaining = meta.size;
    let expected = meta.clone();
    send(stream, meta).await?;
    while remaining > 0 {
        let count = remaining.min(CHUNK_SIZE as u64) as usize;
        let (handle, data) = run(move || {
            let mut data = vec![0; count];
            let count = reader.read(&mut data).map_err(fs_error)?;
            if count == 0 {
                return Err(CallError::invalid("文件在读取期间缩短，不能确认输出完整"));
            }
            data.truncate(count);
            Ok((reader, data))
        })
        .await?;
        reader = handle;
        remaining -= data.len() as u64;
        tokio::time::timeout(IDLE, stream.send_data(data))
            .await
            .map_err(|_| idle())??;
    }
    run(move || {
        check_generation(&access, &generation)?;
        let current = access.stat(&path, &generation).map_err(fs_error)?;
        if current.identity != expected.identity || current.revision != expected.revision {
            return Err(CallError::invalid("文件在读取期间变化，不能确认输出完整"));
        }
        Ok(())
    })
    .await
}

async fn write(manager: &Manager, params: WriteParams, stream: &mut BridgeStream) -> Result<()> {
    let _permit = manager.bridge_io().map_err(call_error)?;
    let access = manager.access().clone();
    let WriteParams {
        path,
        generation,
        disposition,
    } = params;
    validate_scope(&path, &generation)?;
    let mode = match disposition {
        WriteDisposition::CreateNew => WriteMode::CreateNew,
        WriteDisposition::Replace => WriteMode::Replace,
        WriteDisposition::IfRevision(revision) => {
            validate_token(&revision)?;
            WriteMode::IfRevision(revision)
        }
    };
    let mut writer = run({
        let (access, path, generation) = (access.clone(), path.clone(), generation.clone());
        move || {
            check_generation(&access, &generation)?;
            access
                .begin_write(&path, &generation, mode)
                .map_err(fs_error)
        }
    })
    .await?;
    send(stream, WriteReady { ready: true }).await?;
    loop {
        match tokio::time::timeout(IDLE, stream.recv()).await {
            Ok(Ok(Some(BridgeMessage::Data(data)))) => {
                writer = run(move || {
                    if let Err(error) = writer.write_all(&data) {
                        abort(writer)?;
                        return Err(fs_error(error));
                    }
                    Ok(writer)
                })
                .await?;
            }
            Ok(Ok(Some(BridgeMessage::Event(event)))) => {
                let commit = match parse::<WriteCommit>(event) {
                    Ok(value) => value.commit,
                    Err(error) => {
                        run(move || abort(writer)).await?;
                        return Err(error);
                    }
                };
                if !commit {
                    return run(move || abort(writer)).await;
                }
                let committed = run(move || {
                    if let Err(error) = check_generation(&access, &generation) {
                        abort(writer)?;
                        return Err(error);
                    }
                    writer
                        .commit()
                        .map(|value| entry(&value, &path))
                        .map_err(fs_error)
                })
                .await?;
                return send(stream, committed).await;
            }
            other => {
                run(move || abort(writer)).await?;
                return match other {
                    Err(_) => Err(idle()),
                    Ok(Err(error)) => Err(error),
                    _ => Err(invalid("文件写入未收到明确的提交或中止消息")),
                };
            }
        }
    }
}

fn abort(writer: gsm_file_access::WriteHandle) -> std::result::Result<(), CallError> {
    writer.abort().map_err(|error| CallError {
        code: CallCode::OutcomeUnknown,
        message: format!("无法确认暂存文件已清理：{error}"),
    })
}

async fn tree(
    manager: &Manager,
    operation: &str,
    params: Object,
    stream: &mut BridgeStream,
) -> Result<()> {
    enum Work {
        Copy(CopyParams),
        Remove(RemoveTreeParams),
    }
    let work = if operation == "copy" {
        let params: CopyParams = parse(params)?;
        validate_scope(&params.source, &params.generation)?;
        valid_path(&params.target).map_err(call_error)?;
        Work::Copy(params)
    } else {
        let params: RemoveTreeParams = parse(params)?;
        validate_scope(&params.path, &params.generation)?;
        validate_token(&params.identity)?;
        Work::Remove(params)
    };
    let permit = tokio::select! {
        permit = manager.bridge_bulk() => permit.map_err(call_error)?,
        reason = cancellation(stream) => return Err(reason),
    };
    let access = manager.access().recursive();
    let stop = StopFlag::default();
    let flag = stop.0.clone();
    let run = run(move || {
        let _permit = permit;
        let check = || {
            if flag.load(Ordering::Acquire) {
                return Err(CallError {
                    code: CallCode::Cancelled,
                    message: "文件操作在提交前中止".into(),
                });
            }
            Ok(())
        };
        match work {
            Work::Copy(p) => {
                check_generation(&access, &p.generation)?;
                crate::tree::copy_with_check(&access, &p.generation, &p.source, &p.target, &check)?;
            }
            Work::Remove(p) => {
                check_generation(&access, &p.generation)?;
                crate::tree::remove_with_check(
                    &access,
                    &p.generation,
                    &p.path,
                    &p.identity,
                    &check,
                )?;
            }
        }
        Ok(())
    });
    tokio::pin!(run);
    tokio::select! {
        biased;
        done = &mut run => done,
        reason = cancellation(stream) => {
            stop.0.store(true, Ordering::Release);
            let done = run.await;
            if done.as_ref().is_err_and(|e| e.code == "cancelled") { Err(reason) } else { done }
        }
    }
}

#[derive(Default)]
struct StopFlag(std::sync::Arc<AtomicBool>);
impl Drop for StopFlag {
    fn drop(&mut self) {
        // Worker 桥接失去对端时终止本地处理；是否提交由最后一个确切的回执决定。
        self.0.store(true, Ordering::Release);
    }
}

async fn cancellation(stream: &mut BridgeStream) -> BridgeError {
    match stream.recv().await {
        Ok(Some(BridgeMessage::Event(event)))
            if parse::<Cancel>(event.clone()).is_ok_and(|v| v.cancel) =>
        {
            BridgeError::new("cancelled", "文件操作已确认中止")
        }
        Err(error) => error,
        _ => invalid("此文件操作仅接收取消事件"),
    }
}

fn validate_scope(path: &str, generation: &str) -> Result<()> {
    valid_path(path).map_err(call_error)?;
    validate_token(generation)
}

fn validate_token(value: &str) -> Result<()> {
    if value.is_empty() || value.len() > 256 || value.contains('\0') {
        return Err(invalid("文件标识或授权代次格式无效"));
    }
    Ok(())
}

fn check_generation(access: &Access, expected: &str) -> std::result::Result<(), CallError> {
    if access.generation().map_err(fs_error)? == expected {
        Ok(())
    } else {
        Err(CallError {
            code: CallCode::Unavailable,
            message: "文件管理授权代次已变更，未执行旧操作".into(),
        })
    }
}

pub(crate) fn entry(value: &gsm_file_access::Entry, path: &str) -> Entry {
    Entry {
        name: value.name.clone(),
        path: path.to_owned(),
        kind: match value.kind {
            EntryKind::File => WireKind::File,
            EntryKind::Directory => WireKind::Directory,
            EntryKind::Other => WireKind::Other,
        },
        size: value.size,
        modified_ms: value.modified_ms,
        identity: value.identity.clone(),
        revision: value.revision.clone(),
    }
}

async fn run<T: Send + 'static>(
    f: impl FnOnce() -> std::result::Result<T, CallError> + Send + 'static,
) -> Result<T> {
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|_| BridgeError::new("outcomeUnknown", "文件处理异常退出，无法确认结果"))?
        .map_err(call_error)
}

fn parse<T: DeserializeOwned>(object: Object) -> Result<T> {
    serde_json::from_value(Value::Object(object)).map_err(|_| invalid("文件桥接参数格式无效"))
}

async fn send(stream: &mut BridgeStream, value: impl Serialize) -> Result<()> {
    let value = serde_json::to_value(value)
        .map_err(|_| BridgeError::new("internal", "无法编码文件操作回执"))?;
    let Value::Object(object) = value else {
        return Err(BridgeError::new("internal", "文件操作回执必须为对象"));
    };
    tokio::time::timeout(IDLE, stream.send_event(object))
        .await
        .map_err(|_| idle())?
}

fn invalid(message: &str) -> BridgeError {
    BridgeError::new("invalidArgument", message)
}

fn idle() -> BridgeError {
    BridgeError::new("timeout", "文件桥接等待对端响应超时")
}

fn call_error(error: CallError) -> BridgeError {
    let code = match error.code {
        CallCode::InvalidArgument => "invalidArgument",
        CallCode::NotFound => "notFound",
        CallCode::Unavailable => "unavailable",
        CallCode::ResourceExhausted => "resourceExhausted",
        CallCode::Internal => "internal",
        CallCode::OutcomeUnknown => "outcomeUnknown",
        CallCode::Cancelled => "cancelled",
    };
    // 桥接错误消息有字节上限，避免长路径覆盖实际错误类别。
    let mut message = error.message;
    if message.len() > 2048 {
        let boundary = message.floor_char_boundary(2045);
        message.truncate(boundary);
        message.push_str("...");
    }
    BridgeError::new(code, message)
}
