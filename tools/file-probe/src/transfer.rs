use crate::actions::{FileTask, Operation, bridge_error, object};
use gsm_file_sdk::{FileClient, WriteDisposition};
use gsm_plugin_sdk::{CallCode, CallError, Object, TaskContext, TaskProgress};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::time::Duration;

const CHUNK: usize = 16 * 1024;
const FIXTURE_BYTES: usize = 2 * 1024 * 1024 + 17;
const HOLD_TIMEOUT: Duration = Duration::from_secs(20);

pub async fn run(task: FileTask, context: &TaskContext) -> Result<Object, CallError> {
    let client = FileClient::for_task(context).map_err(bridge_error)?;
    let request = task.request;
    let generation = &task.generation;
    let path = &request.path;
    match request.operation {
        Operation::Read => {
            let mut stream = client.read(path, generation).await.map_err(bridge_error)?;
            let mut sha = Sha256::new();
            let mut bytes = 0_u64;
            while let Some(data) = tokio::select! {
                biased;
                _ = context.cancelled() => return Err(context.complete_cancelled()),
                next = stream.next_chunk() => next.map_err(bridge_error)?,
            } {
                sha.update(&data);
                bytes += data.len() as u64;
            }
            if bytes != stream.metadata.size {
                return Err(internal("读流字节数与元数据不符"));
            }
            Ok(object(
                json!({"bytes":bytes,"sha256":hex::encode(sha.finalize())}),
            ))
        }
        Operation::Copy | Operation::RemoveTree => {
            let result = if matches!(request.operation, Operation::Copy) {
                let target = request
                    .target
                    .as_deref()
                    .ok_or_else(|| internal("缺少复制目标"))?;
                client.copy(path, target, generation).await.map(|_| ())
            } else {
                let identity = task
                    .identity
                    .as_deref()
                    .ok_or_else(|| internal("缺少绑定的目录标识"))?;
                client
                    .remove_tree(path, identity, generation)
                    .await
                    .map(|_| ())
            };
            match result {
                Err(err) if err.code == "cancelled" && context.is_cancellation_requested() => {
                    Err(context.complete_cancelled())
                }
                Err(err) => Err(bridge_error(err)),
                Ok(()) => Ok(Object::new()),
            }
        }
        operation => {
            let disposition = match request.revision {
                Some(revision) => WriteDisposition::IfRevision(revision),
                None if request.replace => WriteDisposition::Replace,
                None => WriteDisposition::CreateNew,
            };
            let mut writer = client
                .write(path, generation, disposition)
                .await
                .map_err(bridge_error)?;
            let mut sha = Sha256::new();
            let limit = if matches!(operation, Operation::Write) {
                FIXTURE_BYTES
            } else {
                CHUNK
            };
            for offset in (0..limit).step_by(CHUNK) {
                if context.is_cancellation_requested() {
                    writer.abort().await.map_err(bridge_error)?;
                    return Err(context.complete_cancelled());
                }
                let size = (limit - offset).min(CHUNK);
                let data = fixture(offset, size);
                sha.update(&data);
                writer.write_chunk(data).await.map_err(bridge_error)?;
            }
            if matches!(operation, Operation::CancelWrite) {
                let id = context
                    .task_id
                    .as_deref()
                    .ok_or_else(|| internal("缺少宿主任务标识"))?;
                let _ = context
                    .tasks
                    .report_progress(
                        id,
                        TaskProgress {
                            phase: "awaitingCancellation".into(),
                            bytes_transferred: limit as u64,
                            total_bytes: None,
                            bytes_per_second: None,
                        },
                    )
                    .await;
                let cancelled = tokio::select! {
                    error = writer.interrupted() => return Err(bridge_error(error)),
                    _ = context.cancelled() => true,
                    _ = tokio::time::sleep(HOLD_TIMEOUT) => false,
                };
                writer.abort().await.map_err(bridge_error)?;
                return if cancelled {
                    Err(context.complete_cancelled())
                } else {
                    Err(internal("未收到取消请求，已确认中止暂存写入"))
                };
            }
            if context.is_cancellation_requested() {
                writer.abort().await.map_err(bridge_error)?;
                return Err(context.complete_cancelled());
            }
            if matches!(operation, Operation::Abort) {
                writer.abort().await.map_err(bridge_error)?;
                return Ok(object(json!({"aborted":true})));
            }
            let entry = writer.commit().await.map_err(bridge_error)?;
            Ok(object(
                json!({"entry":entry,"bytes":limit,"sha256":hex::encode(sha.finalize())}),
            ))
        }
    }
}

fn fixture(offset: usize, size: usize) -> Vec<u8> {
    (offset..offset + size)
        .map(|pos| ((pos ^ (pos >> 7) ^ (pos >> 15)) % 251) as u8)
        .collect()
}

fn internal(message: &str) -> CallError {
    CallError {
        code: CallCode::Internal,
        message: message.into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fixture_independent_of_chunk_boundaries() {
        let whole = fixture(CHUNK - 5, 21);
        assert_eq!(whole, [fixture(CHUNK - 5, 5), fixture(CHUNK, 16)].concat());
    }
}
