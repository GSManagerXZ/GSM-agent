use super::{ensure_progress, require_success};
use crate::model::{head, kind, params, progress};
use crate::{NetworkClient, NetworkError, RequestOptions, ResponseHead, TransferResult};
use gsm_plugin_sdk::{BridgeMessage, BridgeStream, TaskProgress};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::num::NonZeroU64;

/// 一次经联网插件获取的下载；丢弃即关闭该次桥接流，不影响其他请求。
pub struct DownloadStream {
    stream: Option<BridgeStream>,
    pub response: ResponseHead,
    integrity: Integrity,
    expected_sha256: Option<[u8; 32]>,
    receipt: Option<TransferResult>,
}

pub enum DownloadEvent {
    Data(Vec<u8>),
    Progress(TaskProgress),
}

impl NetworkClient {
    pub async fn open_download(
        &self,
        request: RequestOptions,
        sha256: Option<[u8; 32]>,
        max_bytes_per_second: Option<NonZeroU64>,
    ) -> Result<DownloadStream, NetworkError> {
        self.require_task()?;
        let has_range = request
            .headers
            .iter()
            .any(|field| field.name.eq_ignore_ascii_case("range"));
        let mut fields = params(request)?;
        if let Some(limit) = max_bytes_per_second {
            fields.insert("maxBytesPerSecond".into(), json!(limit));
        }
        let mut stream = self.open("download", fields).await?;
        let response = require_success(head(stream.recv().await?)?)?;
        if response.status == 206 && !has_range {
            return Err(NetworkError::Protocol("没有请求范围，但远端只返回部分文件"));
        }
        Ok(DownloadStream {
            stream: Some(stream),
            integrity: Integrity::new(response.content_length),
            response,
            expected_sha256: sha256,
            receipt: None,
        })
    }
}

impl DownloadStream {
    /// 返回 None 表示帧顺序、完整结束、长度及适用的摘要均已验证。
    pub async fn next(&mut self) -> Result<Option<DownloadEvent>, NetworkError> {
        if self.receipt.is_some() {
            return Ok(None);
        }
        let result = self.next_checked().await;
        if result.is_err() || self.receipt.is_some() {
            // 帧序或完整性失败后关闭流，不允许后续读取恢复为成功。
            self.stream.take();
        }
        result
    }

    async fn next_checked(&mut self) -> Result<Option<DownloadEvent>, NetworkError> {
        let stream = self
            .stream
            .as_mut()
            .ok_or(NetworkError::Protocol("下载流已失败"))?;
        while let Some(message) = stream.recv().await? {
            if let Some(event) = self.integrity.feed(message)? {
                return Ok(Some(event));
            }
        }
        let (count, digest) = self.integrity.verify(self.expected_sha256)?;
        self.receipt = Some(TransferResult {
            response: self.response.clone(),
            bytes_transferred: count,
            sha256: Some(hex::encode(digest)),
        });
        Ok(None)
    }

    pub fn finish(self) -> Result<TransferResult, NetworkError> {
        self.receipt
            .ok_or(NetworkError::Integrity("尚未确认完整下载，不能提交目标"))
    }

    pub(super) fn final_progress(&self) -> Option<TaskProgress> {
        self.receipt.as_ref()?;
        let mut update = self.integrity.done.clone()?;
        update.total_bytes = self.response.content_length;
        Some(update)
    }
}

struct Integrity {
    limit: Option<u64>,
    count: u64,
    digest: Sha256,
    eof: bool,
    done: Option<TaskProgress>,
}

impl Integrity {
    fn new(limit: Option<u64>) -> Self {
        Self {
            limit,
            count: 0,
            digest: Sha256::new(),
            eof: false,
            done: None,
        }
    }

    fn feed(&mut self, message: BridgeMessage) -> Result<Option<DownloadEvent>, NetworkError> {
        Ok(match message {
            BridgeMessage::Data(data) if !self.eof && self.done.is_none() => {
                self.count = self
                    .count
                    .checked_add(data.len() as u64)
                    .ok_or(NetworkError::Limit)?;
                if self.limit.is_some_and(|length| self.count > length) {
                    return Err(NetworkError::Integrity("超过响应声明的长度"));
                }
                self.digest.update(&data);
                Some(DownloadEvent::Data(data))
            }
            BridgeMessage::Event(event)
                if !self.eof && kind(&event) == Some("progress") && self.done.is_none() =>
            {
                let mut update = progress(event)?;
                ensure_progress(&update, "downloading")?;
                update.bytes_transferred = self.count;
                update.total_bytes = self.limit;
                Some(DownloadEvent::Progress(update))
            }
            BridgeMessage::Event(event)
                if !self.eof && kind(&event) == Some("transferComplete") && self.done.is_none() =>
            {
                let update = progress(event)?;
                ensure_progress(&update, "downloading")?;
                self.done = Some(update);
                None
            }
            BridgeMessage::Event(event) if !self.eof && kind(&event) == Some("trailers") => None,
            BridgeMessage::Eof if !self.eof => {
                self.eof = true;
                None
            }
            _ => return Err(NetworkError::Protocol("下载帧顺序无效")),
        })
    }

    fn verify(&self, expected: Option<[u8; 32]>) -> Result<(u64, [u8; 32]), NetworkError> {
        if !self.eof
            || self
                .done
                .as_ref()
                .is_none_or(|done| done.bytes_transferred != self.count)
        {
            return Err(NetworkError::Integrity("缺少完整下载回执"));
        }
        if self.limit.is_some_and(|length| length != self.count) {
            return Err(NetworkError::Integrity("没有收到完整响应正文"));
        }
        let received: [u8; 32] = self.digest.clone().finalize().into();
        if expected.is_some_and(|expected| received != expected) {
            return Err(NetworkError::Integrity("SHA-256 不匹配"));
        }
        Ok((self.count, received))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn complete(bytes: u64) -> BridgeMessage {
        BridgeMessage::Event(
            serde_json::json!({
                "type":"transferComplete", "phase":"downloading", "bytesTransferred":bytes,
            })
            .as_object()
            .unwrap()
            .clone(),
        )
    }

    #[test]
    fn unknown_length_still_requires_complete_receipt_and_digest() {
        let mut stream = Integrity::new(None);
        assert!(matches!(
            stream.feed(BridgeMessage::Data(b"abc".to_vec())),
            Ok(Some(DownloadEvent::Data(_)))
        ));
        stream.feed(complete(3)).unwrap();
        assert!(stream.verify(None).is_err());
        stream.feed(BridgeMessage::Eof).unwrap();
        assert_eq!(
            stream
                .verify(Some(Sha256::digest(b"abc").into()))
                .unwrap()
                .0,
            3
        );
        assert!(stream.verify(Some([0; 32])).is_err());
    }

    #[test]
    fn bounded_length_and_end_of_stream_reject_bad_frames() {
        let mut stream = Integrity::new(Some(3));
        assert!(stream.feed(BridgeMessage::Data(vec![0; 4])).is_err());
        let mut stream = Integrity::new(Some(3));
        stream.feed(BridgeMessage::Data(vec![0; 2])).unwrap();
        stream.feed(complete(2)).unwrap();
        assert!(stream.feed(BridgeMessage::Data(vec![0])).is_err());
        stream.feed(BridgeMessage::Eof).unwrap();
        assert!(stream.verify(None).is_err());
        assert!(stream.feed(BridgeMessage::Eof).is_err());
    }
}
