mod input;

use gsm_file_access::{Access, WriteHandle, WriteMode};
use gsm_network_sdk::{DownloadEvent, NetworkClient, NetworkError, RequestOptions};
use gsm_plugin_sdk::{CallCode, CallError, Object, TaskContext, TaskErrorCode, TaskProgress};
use input::{Input, Inputs, Record, Target};
use serde_json::json;
use std::{
    io::{self, Write},
    path::PathBuf,
    time::Duration,
};
use tokio::{task::spawn_blocking, time::Instant};

const ACTION: &str = "file.offline.download";

pub struct Offline {
    access: Access,
    inputs: Inputs,
}

impl Offline {
    pub fn new(access: Access, dir: PathBuf) -> anyhow::Result<Self> {
        Ok(Self {
            access,
            inputs: Inputs::open(dir)?,
        })
    }

    pub async fn submit(
        &self,
        context: TaskContext,
        request_id: String,
        params: Object,
    ) -> Result<Object, CallError> {
        let Input {
            target,
            url,
            sha256,
        } = input::submission(params)?;
        let record = match self.inputs.load(&request_id)? {
            Some(record) => {
                if !record.matches(&target, &url, sha256) {
                    return Err(error(
                        CallCode::InvalidArgument,
                        "原提交号已绑定不同的离线下载参数；请按原任务查询",
                    ));
                }
                record
            }
            None => {
                let access = self.access.clone();
                let generation = spawn_blocking(move || access.generation())
                    .await
                    .map_err(unknown_io)?
                    .map_err(file_error)?;
                self.inputs
                    .prepare(&request_id, Record::new(target, url, sha256, generation))?
            }
        };
        let snapshot = context
            .tasks
            .submit(ACTION, &request_id, record.task_params())
            .await
            .map_err(|error| match error.code {
                TaskErrorCode::InvalidArgument | TaskErrorCode::Conflict => self::error(
                    CallCode::InvalidArgument,
                    "离线下载任务提交键无效或已用于不同输入",
                ),
                TaskErrorCode::ResourceExhausted => {
                    self::error(CallCode::ResourceExhausted, error.message)
                }
                _ => self::error(
                    CallCode::Unavailable,
                    "无法确认离线下载是否入队；请按原提交键查询",
                ),
            })?;
        let _ = self
            .inputs
            .bind(&request_id, &record.reference, &snapshot.task_id);
        // 只据宿主的终态清除输入中的秘密；扫描有界，不承担派发或状态持久化。
        self.inputs.reap(&context, ACTION).await;
        Ok(object(
            json!({"taskId":snapshot.task_id,"state":snapshot.state}),
        ))
    }

    pub async fn download(
        &self,
        context: TaskContext,
        request_id: String,
        params: Object,
    ) -> Result<Object, CallError> {
        if !context.is_running_task() {
            return Err(error(
                CallCode::InvalidArgument,
                "离线下载必须在宿主持久任务中运行",
            ));
        }
        let task_id = context
            .task_id
            .as_ref()
            .ok_or_else(|| error(CallCode::Internal, "未关联任务 ID"))?;
        let record = self
            .inputs
            .load(&request_id)?
            .filter(|record| record.task_params() == params)
            .ok_or_else(|| {
                error(
                    CallCode::InvalidArgument,
                    "离线下载输入引用与提交者或目标不符",
                )
            })?;
        let result = self.run(&context, task_id, &record).await;
        // 任务已执行，不会自动重派。保留原键和指纹以对账，尽快删除完整 URL。
        let _ = self
            .inputs
            .erase_secret(&request_id, &record.reference, task_id);
        result
    }

    async fn run(
        &self,
        context: &TaskContext,
        task_id: &str,
        record: &Record,
    ) -> Result<Object, CallError> {
        let Some(url) = record.url.as_ref() else {
            return Err(error(
                CallCode::OutcomeUnknown,
                "原下载输入已经回收；请核对原任务和目标",
            ));
        };
        if context.is_cancellation_requested() {
            return Err(context.complete_cancelled());
        }
        let access = self.access.clone();
        let actual = spawn_blocking(move || access.generation())
            .await
            .map_err(unknown_io)?
            .map_err(file_error)?;
        if actual != record.generation {
            return Err(error(
                CallCode::Unavailable,
                "文件管理授权已变；旧任务不会转投新根",
            ));
        }
        let client = NetworkClient::new(context);
        let options = RequestOptions::new(url.clone(), "GSManager file.manager");
        let mut stream = tokio::select! {
            biased;
            _ = context.cancelled() => return Err(context.complete_cancelled()),
            result = client.open_download(options, record.sha256, None) => result.map_err(network_error)?,
        };
        let total = stream.response.content_length;
        let access = self.access.clone();
        let Target { path, overwrite } = record.target.clone();
        let generation = record.generation.clone();
        let mut opening = spawn_blocking(move || {
            access.begin_write(
                &path,
                &generation,
                if overwrite {
                    WriteMode::Replace
                } else {
                    WriteMode::CreateNew
                },
            )
        });
        let mut writer = tokio::select! {
            biased;
            _ = context.cancelled() => {
                drop(stream);
                return match opening.await {
                    Ok(Ok(writer)) => cancelled(context, writer).await,
                    Ok(Err(err)) if uncertain(&err) => Err(error(CallCode::OutcomeUnknown, "无法核对取消后的暂存状态")),
                    Ok(Err(_)) => Err(context.complete_cancelled()),
                    Err(error) => Err(unknown_io(error)),
                };
            }
            result = &mut opening => result.map_err(unknown_io)?.map_err(file_error)?,
        };
        let start = Instant::now();
        let mut sampled = start;
        let mut written = 0u64;
        report(context, task_id, "downloading", total, 0, start).await;
        loop {
            let event = tokio::select! {
                biased;
                _ = context.cancelled() => {
                    drop(stream);
                    return cancelled(context, writer).await;
                }
                event = stream.next() => event,
            };
            match event {
                Ok(Some(DownloadEvent::Data(data))) => {
                    let size = data.len() as u64;
                    let mut writing = spawn_blocking(move || {
                        let result = writer.write_all(&data);
                        (writer, result)
                    });
                    let (returned, result) = tokio::select! {
                        biased;
                        _ = context.cancelled() => {
                            drop(stream);
                            let (writer, _) = writing.await.map_err(unknown_io)?;
                            return cancelled(context, writer).await;
                        }
                        result = &mut writing => result.map_err(unknown_io)?,
                    };
                    writer = returned;
                    if let Err(err) = result {
                        drop(stream);
                        return fail_write(writer, file_error(err)).await;
                    }
                    written += size;
                    if sampled.elapsed() >= Duration::from_millis(500) {
                        report(context, task_id, "downloading", total, written, start).await;
                        sampled = Instant::now();
                    }
                }
                Ok(Some(DownloadEvent::Progress(_))) => {}
                Ok(None) => break,
                Err(err) => {
                    drop(stream);
                    return fail_write(writer, network_error(err)).await;
                }
            }
        }
        let received = match stream.finish() {
            Ok(received) if received.bytes_transferred == written => received,
            _ => {
                return fail_write(
                    writer,
                    error(CallCode::Internal, "已写入字节与完整下载回执不符"),
                )
                .await;
            }
        };
        report(context, task_id, "publishing", total, written, start).await;
        if context.is_cancellation_requested() {
            return cancelled(context, writer).await;
        }
        // 截止点：从把事务交给执行器发布开始，只接受实际结果，不因后来的取消反删目标。
        spawn_blocking(move || writer.commit())
            .await
            .map_err(unknown_io)?
            .map_err(file_error)?;
        let mut result =
            object(json!({"bytesWritten": written.to_string(), "sha256": received.sha256}));
        if context.is_cancellation_requested() {
            result.insert("cancellationIgnored".into(), json!(true));
        }
        Ok(result)
    }
}

async fn report(
    context: &TaskContext,
    id: &str,
    phase: &str,
    total: Option<u64>,
    bytes: u64,
    start: Instant,
) {
    let millis = start.elapsed().as_millis();
    let speed =
        (millis != 0).then(|| ((bytes as u128 * 1000) / millis).min(u64::MAX as u128) as u64);
    let _ = context
        .tasks
        .report_progress(
            id,
            TaskProgress {
                phase: phase.into(),
                bytes_transferred: bytes,
                total_bytes: total,
                bytes_per_second: speed,
            },
        )
        .await;
}

async fn cancelled(context: &TaskContext, writer: WriteHandle) -> Result<Object, CallError> {
    abort(writer).await?;
    Err(context.complete_cancelled())
}

async fn fail_write(writer: WriteHandle, cause: CallError) -> Result<Object, CallError> {
    abort(writer).await?;
    Err(cause)
}

async fn abort(writer: WriteHandle) -> Result<(), CallError> {
    spawn_blocking(move || writer.abort())
        .await
        .map_err(unknown_io)?
        .map_err(|_| {
            error(
                CallCode::OutcomeUnknown,
                "未能确认暂存已清理；请核对原任务，不要重放",
            )
        })
}

fn network_error(err: NetworkError) -> CallError {
    // 源站及桥接错误不回显请求 URL、重定向地址或服务端正文。
    let (code, text) = match err {
        NetworkError::Bridge { code, .. } => match code.as_str() {
            "missing" => (
                CallCode::Unavailable,
                "联网插件未安装；从节点插件管理补装并启用",
            ),
            "disabled" => (CallCode::Unavailable, "联网插件已禁用；从节点插件管理启用"),
            "notReady" => (CallCode::Unavailable, "联网插件未就绪；请检查其运行状态"),
            "incompatible" => (CallCode::Unavailable, "联网插件契约不兼容；请更新其版本"),
            "outcomeUnknown" => (CallCode::Unavailable, "联网插件连接中断，未发布目标"),
            _ => (
                CallCode::Unavailable,
                "源站连接、重定向、TLS 或响应传输失败；未发布目标",
            ),
        },
        NetworkError::Status(status) => {
            return error(
                CallCode::Unavailable,
                format!("源站返回 HTTP {status}；未发布目标"),
            );
        }
        NetworkError::Integrity(_) | NetworkError::Protocol(_) => (
            CallCode::Internal,
            "下载响应不完整、长度或校验摘要不符；未发布目标",
        ),
        NetworkError::Limit => (CallCode::ResourceExhausted, "离线下载正文超出范围"),
        _ => (CallCode::InvalidArgument, "离线下载请求无效"),
    };
    error(code, text)
}

fn uncertain(err: &io::Error) -> bool {
    matches!(
        err.kind(),
        io::ErrorKind::ConnectionAborted
            | io::ErrorKind::BrokenPipe
            | io::ErrorKind::UnexpectedEof
            | io::ErrorKind::TimedOut
    )
}
fn file_error(err: io::Error) -> CallError {
    if uncertain(&err) {
        return error(
            CallCode::OutcomeUnknown,
            "文件执行器回执不完整，请核对原任务和目标，不要重放",
        );
    }
    crate::management::fs_error(err)
}
fn unknown_io(_: tokio::task::JoinError) -> CallError {
    error(
        CallCode::OutcomeUnknown,
        "文件执行已中断，无法确定原操作结果",
    )
}
fn error(code: CallCode, message: impl Into<String>) -> CallError {
    CallError {
        code,
        message: message.into(),
    }
}
fn object(value: serde_json::Value) -> Object {
    value.as_object().cloned().expect("expected object")
}
