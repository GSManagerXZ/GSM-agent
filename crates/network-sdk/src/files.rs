mod download;

pub use download::{DownloadEvent, DownloadStream};

use crate::model::{CHUNK_BYTES, decode, encode, kind, params, progress};
use crate::{
    DownloadOptions, NetworkClient, NetworkError, ResponseHead, TransferResult, UploadOptions,
};
use gsm_plugin_sdk::{BridgeMessage, BridgeReceiver, BridgeSender, TaskProgress};
use serde_json::json;
#[cfg(not(windows))]
use std::io;
use std::path::Path;
use tempfile::NamedTempFile;
use tokio::{
    fs::File,
    io::{AsyncReadExt, AsyncWriteExt},
};

#[cfg(windows)]
mod windows;

impl NetworkClient {
    pub async fn download(
        &self,
        options: DownloadOptions,
        mut on_progress: impl FnMut(&TaskProgress) + Send,
    ) -> Result<TransferResult, NetworkError> {
        let mut stream = self
            .open_download(
                options.request,
                options.sha256,
                options.max_bytes_per_second,
            )
            .await?;
        let staged = stage(&options.destination)?;
        let mut target = File::from_std(
            staged
                .as_file()
                .try_clone()
                .map_err(|e| NetworkError::io("打开下载暂存文件", e))?,
        );
        while let Some(event) = stream.next().await? {
            match event {
                DownloadEvent::Data(data) => target
                    .write_all(&data)
                    .await
                    .map_err(|e| NetworkError::io("写入下载暂存文件", e))?,
                DownloadEvent::Progress(update) => {
                    self.forward_progress(&update, &mut on_progress).await;
                }
            }
        }
        let complete = stream.final_progress();
        let receipt = stream.finish()?;
        target
            .flush()
            .await
            .map_err(|e| NetworkError::io("刷新下载暂存文件", e))?;
        target
            .sync_all()
            .await
            .map_err(|e| NetworkError::io("同步下载暂存文件", e))?;
        drop(target);
        publish(staged, &options.destination, options.overwrite)?;
        if let Some(update) = complete {
            self.forward_progress(&update, &mut on_progress).await;
        }
        Ok(receipt)
    }

    pub async fn upload(
        &self,
        options: UploadOptions,
        mut on_progress: impl FnMut(&TaskProgress) + Send,
    ) -> Result<TransferResult, NetworkError> {
        self.require_task()?;
        let (mut file, length) = open_source(&options.source).await?;
        let mut fields = params(options.request)?;
        fields.insert("method".into(), encode(&options.method)?);
        fields.insert("hasBody".into(), json!(true));
        fields.insert("contentLength".into(), json!(length));
        if let Some(limit) = options.max_bytes_per_second {
            fields.insert("maxBytesPerSecond".into(), json!(limit));
        }
        if let Some(multipart) = options.multipart {
            fields.insert("multipart".into(), encode(&multipart)?);
        }
        let (mut sender, mut receiver) = self.open("upload", fields).await?.split();
        let write = send_file(&mut sender, &mut file, length);
        let read = self.upload_receipt(&mut receiver, length, &mut on_progress);
        tokio::pin!(read);
        let response = tokio::select! {
            biased;
            response = &mut read => response?,
            written = write => {
                match written {
                    // 对端可能已经明确回复了 4xx 并停止读正文；保留已解析的回执。
                    Ok(()) | Err(NetworkError::Bridge { .. }) => read.await?,
                    Err(_) => return Err(NetworkError::unknown("本地文件读取中断，远端可能只收到部分文件")),
                }
            }
        };
        Ok(TransferResult {
            response,
            bytes_transferred: length,
            sha256: None,
        })
    }

    async fn upload_receipt(
        &self,
        receiver: &mut BridgeReceiver,
        length: u64,
        on_progress: &mut (impl FnMut(&TaskProgress) + Send),
    ) -> Result<ResponseHead, NetworkError> {
        let mut response = None;
        let mut complete = None;
        let mut eof = false;
        while let Some(message) = receiver.recv().await? {
            match message {
                BridgeMessage::Event(event)
                    if !eof && response.is_none() && kind(&event) == Some("headers") =>
                {
                    let head = decode::<ResponseHead>(event, "上传响应头无效")?;
                    if !(100..600).contains(&head.status) {
                        return Err(NetworkError::unknown("没有取得有效的上传响应状态"));
                    }
                    response = Some(require_success(head)?);
                }
                BridgeMessage::Event(event)
                    if !eof && kind(&event) == Some("progress") && complete.is_none() =>
                {
                    let update = progress(event)?;
                    ensure_progress(&update, "uploading")?;
                    if update.total_bytes != Some(length) || update.bytes_transferred > length {
                        return Err(NetworkError::unknown("上传计数无效，远端结果未知"));
                    }
                    self.forward_progress(&update, on_progress).await;
                }
                BridgeMessage::Event(event)
                    if !eof && kind(&event) == Some("transferComplete") && complete.is_none() =>
                {
                    let update = progress(event)?;
                    ensure_progress(&update, "uploading")?;
                    if update.total_bytes != Some(length) || update.bytes_transferred != length {
                        return Err(NetworkError::unknown("远端未确认上传的完整正文"));
                    }
                    complete = Some(update);
                }
                BridgeMessage::Data(_) | BridgeMessage::Event(_) if !eof && response.is_some() => {}
                BridgeMessage::Eof if !eof => eof = true,
                _ => return Err(NetworkError::unknown("上传回执帧顺序异常，远端结果未知")),
            }
        }
        let update = complete
            .filter(|_| eof)
            .ok_or(NetworkError::unknown("缺少明确的上传完成回执"))?;
        let response = response.ok_or(NetworkError::unknown("缺少明确的上传响应"))?;
        self.forward_progress(&update, on_progress).await;
        Ok(response)
    }

    async fn forward_progress(
        &self,
        update: &TaskProgress,
        on_progress: &mut (impl FnMut(&TaskProgress) + Send),
    ) {
        on_progress(update);
        // 状态通道暂时不可用不应把仍有效的传输变成写操作失败。
        let _ =
            tokio::time::timeout(std::time::Duration::from_millis(250), self.report(update)).await;
    }
}

fn ensure_progress(update: &TaskProgress, phase: &str) -> Result<(), NetworkError> {
    if update.phase != phase
        || update
            .total_bytes
            .is_some_and(|size| update.bytes_transferred > size)
    {
        return Err(NetworkError::Protocol("进度方向或范围错误"));
    }
    Ok(())
}

fn require_success(head: ResponseHead) -> Result<ResponseHead, NetworkError> {
    if head.is_success() {
        Ok(head)
    } else {
        Err(NetworkError::Status(head.status))
    }
}

async fn send_file(
    sender: &mut BridgeSender,
    file: &mut File,
    length: u64,
) -> Result<(), NetworkError> {
    let mut remaining = length;
    let mut bytes = vec![0; CHUNK_BYTES];
    while remaining > 0 {
        let count = remaining.min(CHUNK_BYTES as u64) as usize;
        file.read_exact(&mut bytes[..count])
            .await
            .map_err(|e| NetworkError::io("读取上传文件", e))?;
        sender.send_data(bytes[..count].to_vec()).await?;
        remaining -= count as u64;
    }
    sender.send_eof().await?;
    Ok(())
}

async fn open_source(path: &Path) -> Result<(File, u64), NetworkError> {
    let before = tokio::fs::metadata(path)
        .await
        .map_err(|e| NetworkError::io("检查上传源文件", e))?;
    if !before.is_file() {
        return Err(NetworkError::Invalid("上传源必须是普通文件"));
    }
    let mut options = tokio::fs::OpenOptions::new();
    options.read(true);
    // 元数据查询后若被换成 FIFO，打开也不能阻塞。
    #[cfg(unix)]
    options.custom_flags(libc::O_NONBLOCK);
    let file = options
        .open(path)
        .await
        .map_err(|e| NetworkError::io("打开上传源文件", e))?;
    let held = file
        .metadata()
        .await
        .map_err(|e| NetworkError::io("验证上传源句柄", e))?;
    if !held.is_file() {
        return Err(NetworkError::Invalid("上传源必须是普通文件"));
    }
    Ok((file, held.len()))
}

fn stage(path: &Path) -> Result<NamedTempFile, NetworkError> {
    if path.file_name().is_none() {
        return Err(NetworkError::Invalid("下载目标必须指定文件名"));
    }
    let parent = path
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let mut builder = tempfile::Builder::new();
    builder.prefix(".gsm-download-");
    #[cfg(windows)]
    let staged = windows::stage(&builder, parent);
    #[cfg(not(windows))]
    let staged = builder.tempfile_in(parent);
    staged.map_err(|e| NetworkError::io("创建下载暂存文件", e))
}

#[cfg(windows)]
fn publish(staged: NamedTempFile, destination: &Path, overwrite: bool) -> Result<(), NetworkError> {
    windows::publish(staged, destination, overwrite)
        .map_err(|e| NetworkError::io("保留权限并提交下载目标", e))
}

#[cfg(not(windows))]
fn publish(staged: NamedTempFile, destination: &Path, overwrite: bool) -> Result<(), NetworkError> {
    if overwrite {
        match std::fs::symlink_metadata(destination) {
            Ok(info) if !info.is_file() => {
                return Err(NetworkError::Invalid("不以普通文件替换符号链接或特殊条目"));
            }
            Err(e) if e.kind() != io::ErrorKind::NotFound => {
                return Err(NetworkError::io("检查原下载目标", e));
            }
            _ => {}
        }
        staged.persist(destination)
    } else {
        staged.persist_noclobber(destination)
    }
    .map(|_| ())
    .map_err(|e| NetworkError::io("提交下载目标", e.error))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, io::Write};

    #[test]
    fn commit_respects_explicit_overwrite_and_keeps_old_data_on_conflict() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("output.bin");
        fs::write(&path, b"old").unwrap();
        let mut pending = stage(&path).unwrap();
        pending.write_all(b"new").unwrap();
        assert!(publish(pending, &path, false).is_err());
        assert_eq!(fs::read(&path).unwrap(), b"old");
        assert_eq!(fs::read_dir(tmp.path()).unwrap().count(), 1);
        let mut pending = stage(&path).unwrap();
        pending.write_all(b"new").unwrap();
        publish(pending, &path, true).unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"new");
    }

    #[tokio::test]
    async fn upload_rejects_directory_but_allows_normal_empty_file() {
        let tmp = tempfile::tempdir().unwrap();
        assert!(open_source(tmp.path()).await.is_err());
        let empty = tmp.path().join("empty.bin");
        fs::write(&empty, []).unwrap();
        assert_eq!(open_source(&empty).await.unwrap().1, 0);
    }
}
