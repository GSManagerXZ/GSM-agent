use crate::model::{error, invalid};
use gsm_network_sdk::{DownloadEvent, NetworkClient, NetworkError, RequestOptions};
use gsm_plugin_sdk::{CallCode, CallError, TaskContext, TaskProgress};
use serde_json::Value;
use sha1::Sha1;
use sha2::{Digest, Sha256};
use std::path::Path;
use tokio::io::AsyncWriteExt;

/// MSL 要求请求携带特定 User-Agent 以解除限流。
pub(crate) fn user_agent() -> String {
    "GSManager-Server/3.0".to_owned()
}

pub(crate) async fn get_json(
    client: &NetworkClient,
    url: &str,
    stage: &str,
) -> Result<Value, CallError> {
    let response = client
        .request(RequestOptions::new(url, user_agent()), "GET", None)
        .await
        .map_err(|cause| net_error(stage, url, cause))?;
    if !response.head.is_success() {
        return Err(error(
            CallCode::Unavailable,
            format!("{stage}失败：{url} 返回 HTTP {}", response.head.status),
        ));
    }
    serde_json::from_slice(&response.body).map_err(|_| {
        error(
            CallCode::Unavailable,
            format!("{stage}失败：{url} 返回的内容不是有效 JSON"),
        )
    })
}

pub(crate) async fn get_text(
    client: &NetworkClient,
    url: &str,
    stage: &str,
) -> Result<String, CallError> {
    let response = client
        .request(RequestOptions::new(url, user_agent()), "GET", None)
        .await
        .map_err(|cause| net_error(stage, url, cause))?;
    if !response.head.is_success() {
        return Err(error(
            CallCode::Unavailable,
            format!("{stage}失败：{url} 返回 HTTP {}", response.head.status),
        ));
    }
    Ok(String::from_utf8_lossy(&response.body).into_owned())
}

pub(crate) fn net_error(stage: &str, url: &str, cause: NetworkError) -> CallError {
    let mut failure: CallError = cause.into();
    failure.message = format!("{stage}失败（{url}）：{}", failure.message);
    failure
}

pub(crate) struct Downloaded {
    pub(crate) size: u64,
    pub(crate) sha1: String,
    pub(crate) sha256: String,
}

#[derive(Clone, Copy)]
pub(crate) enum Expected<'a> {
    None,
    Sha1(&'a str),
    Sha256(&'a str),
}

/// 下载到目标同目录的暂存文件，校验完整性与摘要后才提交；失败时暂存文件自动删除。
pub(crate) async fn download(
    client: &NetworkClient,
    url: &str,
    destination: &Path,
    expected: Expected<'_>,
    overwrite: bool,
    context: &TaskContext,
) -> Result<Downloaded, CallError> {
    let parent = destination
        .parent()
        .ok_or_else(|| invalid("下载目标缺少父目录"))?;
    std::fs::create_dir_all(parent).map_err(|cause| {
        error(
            CallCode::Unavailable,
            format!("创建下载目录 {} 失败：{cause}", parent.display()),
        )
    })?;
    let staged = tempfile::Builder::new()
        .prefix(".gsm-minecraft-")
        .tempfile_in(parent)
        .map_err(|cause| {
            error(
                CallCode::Unavailable,
                format!("创建下载暂存文件失败：{cause}"),
            )
        })?;
    let file = staged.as_file().try_clone().map_err(|cause| {
        error(
            CallCode::Unavailable,
            format!("打开下载暂存文件失败：{cause}"),
        )
    })?;
    let mut writer = tokio::fs::File::from_std(file);
    let mut sha1 = Sha1::new();
    let mut sha256 = Sha256::new();
    let mut size = 0u64;
    let mut stream = client
        .open_download(RequestOptions::new(url, user_agent()), None, None)
        .await
        .map_err(|cause| net_error("下载", url, cause))?;
    while let Some(event) = stream
        .next()
        .await
        .map_err(|cause| net_error("下载", url, cause))?
    {
        match event {
            DownloadEvent::Data(bytes) => {
                size = size
                    .checked_add(bytes.len() as u64)
                    .ok_or_else(|| error(CallCode::Unavailable, "下载文件超过可表示的大小"))?;
                sha1.update(&bytes);
                sha256.update(&bytes);
                writer.write_all(&bytes).await.map_err(|cause| {
                    error(
                        CallCode::Unavailable,
                        format!("写入下载暂存文件失败：{cause}"),
                    )
                })?;
            }
            DownloadEvent::Progress(update) => report(context, update).await,
        }
    }
    let receipt = stream
        .finish()
        .map_err(|cause| net_error("下载", url, cause))?;
    if receipt.bytes_transferred != size {
        return Err(error(
            CallCode::Unavailable,
            "下载字节数与收到的正文不一致；已丢弃本次下载",
        ));
    }
    writer.flush().await.map_err(|cause| {
        error(
            CallCode::Unavailable,
            format!("刷新下载暂存文件失败：{cause}"),
        )
    })?;
    writer.sync_all().await.map_err(|cause| {
        error(
            CallCode::Unavailable,
            format!("同步下载暂存文件失败：{cause}"),
        )
    })?;
    drop(writer);
    let sha1 = hex::encode(sha1.finalize());
    let sha256 = hex::encode(sha256.finalize());
    match expected {
        Expected::None => {}
        Expected::Sha1(value) => ensure_digest("SHA-1", value, &sha1)?,
        Expected::Sha256(value) => ensure_digest("SHA-256", value, &sha256)?,
    }
    if destination.exists() {
        if !overwrite {
            return Err(error(
                CallCode::Unavailable,
                format!(
                    "下载目标 {} 已存在且本次不允许覆盖；未提交新文件",
                    destination.display()
                ),
            ));
        }
        std::fs::remove_file(destination).map_err(|cause| {
            error(
                CallCode::Unavailable,
                format!("替换原下载文件 {} 失败：{cause}", destination.display()),
            )
        })?;
    }
    staged.persist(destination).map_err(|cause| {
        error(
            CallCode::Unavailable,
            format!(
                "提交下载文件 {} 失败：{}",
                destination.display(),
                cause.error
            ),
        )
    })?;
    Ok(Downloaded { size, sha1, sha256 })
}

fn ensure_digest(kind: &str, expected: &str, actual: &str) -> Result<(), CallError> {
    let expected = expected.trim().to_ascii_lowercase();
    if expected.is_empty() || expected != actual {
        return Err(error(
            CallCode::Unavailable,
            format!("下载文件{kind}校验失败：期望 {expected}，实际 {actual}；已丢弃本次下载"),
        ));
    }
    Ok(())
}

async fn report(context: &TaskContext, update: TaskProgress) {
    if let Some(task_id) = context.task_id.as_ref() {
        let _ = context.tasks.report_progress(task_id, update).await;
    }
}
