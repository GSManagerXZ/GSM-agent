use super::AgentApi;
use crate::{lifecycle::StreamRouteError, store::valid_identifier, worker::stream};
use gsm_node_api::{FileTransfer, TransferBody, TransferDownload, TransferGrant, proto};
use gsm_plugin_sdk::{StreamCode, StreamError, StreamMethod, file_transfer as wire};
use serde::de::DeserializeOwned;
use std::{io, num::NonZeroU64, time::Duration};
use tokio::time::timeout;
use tokio_stream::StreamExt;
use tonic::{Code, Status};

const CONTROL_TIMEOUT: Duration = Duration::from_secs(10);
const UPLOAD_IDLE: Duration = Duration::from_secs(60);

#[tonic::async_trait]
impl FileTransfer for AgentApi {
    fn endpoint(&self) -> &str {
        self.https_endpoint.as_deref().unwrap_or("")
    }

    fn ready(&self) -> bool {
        self.https_endpoint.is_some()
            && self
                .runtime
                .has_unique_stream_provider(StreamMethod::FileTransfer)
    }

    async fn create(&self, request: proto::CreateTransferRequest) -> Result<TransferGrant, Status> {
        let (direction, limit) = validate(&request)?;
        let (_, mut output) = self
            .open_file_stream(wire::Request::Create {
                direction,
                path: request.path,
                overwrite: request.overwrite,
                max_bytes_per_second: limit,
            })
            .await?;
        let grant: wire::Grant = control(&mut output).await?;
        Ok(TransferGrant {
            id: grant.id,
            ticket: grant.ticket,
            expires_at_unix_seconds: grant.expires_at_unix_seconds,
        })
    }

    async fn status(&self, request: proto::TransferQuery) -> Result<proto::TransferStatus, Status> {
        if !wire::valid_key(&request.transfer_id) {
            return Err(Status::invalid_argument("传输 ID 格式无效"));
        }
        let (_, mut output) = self
            .open_file_stream(wire::Request::Status {
                id: request.transfer_id.clone(),
            })
            .await?;
        let snapshot: wire::Snapshot = control(&mut output).await?;
        let state = match snapshot.state {
            wire::State::Ready => proto::TransferState::Ready,
            wire::State::InProgress => proto::TransferState::InProgress,
            wire::State::Complete => proto::TransferState::Complete,
            wire::State::Failed => proto::TransferState::Failed,
            wire::State::Expired => proto::TransferState::Expired,
            wire::State::OutcomeUnknown => proto::TransferState::OutcomeUnknown,
        };
        Ok(proto::TransferStatus {
            transfer_id: request.transfer_id,
            state: state as i32,
            bytes_transferred: snapshot.bytes_transferred,
            total_size: snapshot.total_size,
            error: snapshot.error,
        })
    }

    async fn download(&self, id: String, ticket: String) -> Result<TransferDownload, Status> {
        let (_, mut output) = self
            .open_file_stream(wire::Request::Begin {
                id,
                ticket,
                direction: wire::Direction::Download,
                content_length: None,
            })
            .await?;
        let opened: wire::Opened = control(&mut output).await?;
        let size = opened
            .size
            .ok_or_else(|| Status::internal("提供方未返回文件大小"))?;
        let name = opened
            .name
            .ok_or_else(|| Status::internal("提供方未返回文件名"))?;
        if size == 0 {
            if control_event(&mut output).await?.is_some() {
                return Err(Status::internal("空文件返回了多余正文"));
            }
            return Ok(TransferDownload {
                body: TransferBody::empty(),
                size,
                name,
            });
        }
        let body = download_body(async_stream::try_stream! {
            let mut remaining = size;
            while remaining > 0 {
                let data = output.next().await.map_err(body_error)?
                    .ok_or_else(|| io::Error::new(io::ErrorKind::UnexpectedEof, "文件传输未完成"))?;
                if data.is_empty() || data.len() as u64 > remaining {
                    Err(io::Error::new(io::ErrorKind::InvalidData, "文件传输长度不符"))?;
                }
                remaining -= data.len() as u64;
                if remaining == 0 && output.next().await.map_err(body_error)?.is_some() {
                    Err(io::Error::new(io::ErrorKind::InvalidData, "文件传输返回了多余正文"))?;
                }
                yield axum_bytes(data);
            }
        });
        // 正文由 Hyper 按需拉取；断开连接会丢弃流并通知 Worker 清理此传输。
        Ok(TransferDownload { body, size, name })
    }

    async fn upload(
        &self,
        id: String,
        ticket: String,
        length: Option<u64>,
        body: TransferBody,
    ) -> Result<(), Status> {
        let (input, mut output) = self
            .open_file_stream(wire::Request::Begin {
                id,
                ticket,
                direction: wire::Direction::Upload,
                content_length: length,
            })
            .await?;
        let opened: wire::Opened = control(&mut output).await?;
        if opened.size != length || opened.name.is_some() {
            return Err(Status::internal("上传提供方回执与请求不符"));
        }
        let mut inbound = body.into_data_stream();
        while let Some(payload) = timeout(UPLOAD_IDLE, inbound.next())
            .await
            .map_err(|_| Status::deadline_exceeded("上传正文长时间没有进度"))?
        {
            let payload = payload.map_err(|_| Status::aborted("上传正文中断"))?;
            for chunk in payload.chunks(wire::CHUNK_BYTES) {
                input.send(chunk.to_vec()).await.map_err(to_status)?;
                expect_event(&mut output, wire::WRITE_ACK).await?;
            }
        }
        input.send(Vec::new()).await.map_err(to_status)?;
        expect_event(&mut output, wire::PUBLISHED)
            .await
            .map_err(|error| {
                if matches!(error.code(), Code::Unavailable | Code::DeadlineExceeded) {
                    Status::aborted("上传发布结果未知；请核对状态和目标，不要重放")
                } else {
                    error
                }
            })
    }
}

impl AgentApi {
    async fn open_file_stream(
        &self,
        request: wire::Request,
    ) -> Result<(stream::Input, stream::Output), Status> {
        let payload = serde_json::to_vec(&request)
            .map_err(|_| Status::invalid_argument("文件传输控制参数不可编码"))?;
        let opening = self
            .runtime
            .open_unique_stream(StreamMethod::FileTransfer, payload)
            .map_err(|error| match error {
                StreamRouteError::Worker(error) => to_status(error),
                _ => Status::unavailable("节点没有唯一就绪的 HTTPS 文件传输提供方"),
            })?;
        timeout(CONTROL_TIMEOUT, opening.split())
            .await
            .map_err(|_| Status::deadline_exceeded("等待文件传输提供方超时"))?
            .map_err(to_status)
    }
}

fn validate(
    request: &proto::CreateTransferRequest,
) -> Result<(wire::Direction, Option<NonZeroU64>), Status> {
    use proto::TransferDirection;
    if !valid_identifier(&request.request_id)
        || request.path.is_empty()
        || request.path.len() > 16 * 1024
        || request.path.contains('\0')
    {
        return Err(Status::invalid_argument("传输请求标识或文件路径格式无效"));
    }
    match TransferDirection::try_from(request.direction) {
        Ok(TransferDirection::Download) if request.overwrite => {
            Err(Status::invalid_argument("下载不可指定覆盖节点文件"))
        }
        Ok(TransferDirection::Download) => Ok((
            wire::Direction::Download,
            request.max_bytes_per_second.and_then(NonZeroU64::new),
        )),
        Ok(TransferDirection::Upload) if request.max_bytes_per_second.is_some() => {
            Err(Status::invalid_argument("上传不可指定下载速率"))
        }
        Ok(TransferDirection::Upload) => Ok((wire::Direction::Upload, None)),
        _ => Err(Status::invalid_argument("必须指定上传或下载")),
    }
}

async fn control_event(output: &mut stream::Output) -> Result<Option<Vec<u8>>, Status> {
    timeout(CONTROL_TIMEOUT, output.next())
        .await
        .map_err(|_| Status::deadline_exceeded("等待文件传输提供方回执超时"))?
        .map_err(to_status)
}

async fn control<T: DeserializeOwned>(output: &mut stream::Output) -> Result<T, Status> {
    let data = control_event(output)
        .await?
        .ok_or_else(|| Status::unavailable("文件传输提供方未给出回执"))?;
    serde_json::from_slice(&data).map_err(|_| Status::internal("文件传输提供方返回非法控制消息"))
}

async fn expect_event(output: &mut stream::Output, expected: &[u8]) -> Result<(), Status> {
    match control_event(output).await? {
        Some(event) if event == expected => Ok(()),
        Some(_) => Err(Status::internal("文件传输提供方返回错误的写入回执")),
        None => Err(Status::unavailable("文件传输提供方未给出写入回执")),
    }
}

fn axum_bytes(data: Vec<u8>) -> gsm_node_api::TransferBytes {
    gsm_node_api::TransferBytes::from(data)
}

fn download_body(
    stream: impl tokio_stream::Stream<Item = io::Result<gsm_node_api::TransferBytes>> + Send + 'static,
) -> TransferBody {
    TransferBody::from_stream(stream)
}

fn body_error(_: StreamError) -> io::Error {
    io::Error::other("文件传输已中断")
}

fn to_status(error: StreamError) -> Status {
    match error.code {
        StreamCode::InvalidArgument => Status::invalid_argument(error.message),
        StreamCode::NotFound => Status::not_found(error.message),
        StreamCode::Unavailable => Status::unavailable(error.message),
        StreamCode::ResourceExhausted => Status::resource_exhausted(error.message),
        StreamCode::Internal => Status::internal(error.message),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn download_rate_is_exact_and_only_download_can_set_it() {
        let mut request = proto::CreateTransferRequest {
            request_id: "req-1".into(),
            direction: 2,
            path: "/source".into(),
            max_bytes_per_second: Some(u64::MAX),
            overwrite: false,
        };
        assert_eq!(validate(&request).unwrap().1.unwrap().get(), u64::MAX);
        request.max_bytes_per_second = Some(0);
        assert!(validate(&request).unwrap().1.is_none());
        request.direction = 1;
        assert!(validate(&request).is_err());
        request.max_bytes_per_second = None;
        request.overwrite = true;
        assert_eq!(validate(&request).unwrap().0, wire::Direction::Upload);
    }
}
