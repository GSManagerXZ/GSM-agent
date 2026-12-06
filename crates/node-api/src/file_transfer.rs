use crate::{Backend, access, proto};
use axum::{
    Router,
    extract::{Path, Request, State},
    response::{IntoResponse, Response},
    routing::any,
};
use http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use std::sync::Arc;
use tonic::{Code, Status};

const ROUTE_PREFIX: &str = "/gsm/file-transfer";

pub use axum::body::{Body as TransferBody, Bytes as TransferBytes};

pub struct TransferGrant {
    pub id: String,
    pub ticket: String,
    pub expires_at_unix_seconds: i64,
}

pub struct TransferDownload {
    pub body: TransferBody,
    pub size: u64,
    /// 单个文件名，不是路径。
    pub name: String,
}

#[tonic::async_trait]
pub trait FileTransfer: Send + Sync {
    fn endpoint(&self) -> &str;
    fn ready(&self) -> bool;
    async fn create(&self, request: proto::CreateTransferRequest) -> Result<TransferGrant, Status>;
    async fn status(&self, request: proto::TransferQuery) -> Result<proto::TransferStatus, Status>;
    async fn download(&self, id: String, ticket: String) -> Result<TransferDownload, Status>;
    async fn upload(
        &self,
        id: String,
        ticket: String,
        length: Option<u64>,
        body: TransferBody,
    ) -> Result<(), Status>;
}

pub(crate) fn routes<B: Backend>(router: Router, backend: Arc<B>) -> Router {
    router.merge(
        Router::new()
            .route(
                &format!("{ROUTE_PREFIX}/{{id}}/{{ticket}}"),
                any(exchange::<B>),
            )
            .with_state(backend),
    )
}

pub(crate) fn grant_reply(
    endpoint: &str,
    grant: TransferGrant,
) -> Result<proto::TransferAccess, Status> {
    grant_reply_at(endpoint, ROUTE_PREFIX, grant)
}

pub(crate) fn grant_reply_at(
    endpoint: &str,
    prefix: &'static str,
    grant: TransferGrant,
) -> Result<proto::TransferAccess, Status> {
    let uri = access::endpoint_uri(endpoint)
        .ok_or_else(|| Status::unavailable("节点未配置可发布的 HTTP(S) 端点"))?;
    if !valid_key(&grant.id) || !valid_key(&grant.ticket) || grant.expires_at_unix_seconds <= 0 {
        return Err(Status::internal("文件传输提供方返回的票据格式无效"));
    }
    let authority = uri.authority().expect("validated HTTPS authority");
    let url = format!(
        "{}://{authority}{prefix}/{}/{}",
        uri.scheme_str().expect("validated HTTP scheme"),
        grant.id,
        grant.ticket
    );
    Ok(proto::TransferAccess {
        transfer_id: grant.id,
        https_url: url,
        expires_at_unix_seconds: grant.expires_at_unix_seconds,
    })
}

async fn exchange<B: Backend>(
    State(backend): State<Arc<B>>,
    Path((id, ticket)): Path<(String, String)>,
    request: Request,
) -> Response {
    let mut response = dispatch(backend.as_ref(), id, ticket, request).await;
    let headers = response.headers_mut();
    // 仅受限票据可获取数据；没有 cookie、凭据授权或管理 RPC 的 CORS。
    headers.insert(
        header::ACCESS_CONTROL_ALLOW_ORIGIN,
        HeaderValue::from_static("*"),
    );
    headers.insert(
        header::ACCESS_CONTROL_EXPOSE_HEADERS,
        HeaderValue::from_static("Content-Disposition"),
    );
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    response
}

async fn dispatch<B: Backend>(
    backend: &B,
    id: String,
    ticket: String,
    request: Request,
) -> Response {
    if !valid_key(&id) || !valid_key(&ticket) || request.uri().query().is_some() {
        return StatusCode::NOT_FOUND.into_response();
    }
    let Some(provider) = backend.file_transfer().filter(|provider| provider.ready()) else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    match *request.method() {
        Method::OPTIONS => {
            let mut response = StatusCode::NO_CONTENT.into_response();
            let headers = response.headers_mut();
            headers.insert(
                header::ACCESS_CONTROL_ALLOW_METHODS,
                HeaderValue::from_static("GET, PUT"),
            );
            headers.insert(
                header::ACCESS_CONTROL_ALLOW_HEADERS,
                HeaderValue::from_static("Content-Type"),
            );
            response
        }
        Method::GET => {
            // 不提供 Range 或 HEAD，避免误消费一次性下载票据。
            if request.headers().contains_key(header::RANGE) {
                return StatusCode::RANGE_NOT_SATISFIABLE.into_response();
            }
            match provider.download(id, ticket).await {
                Ok(download) => {
                    let mut response = Response::new(download.body);
                    let headers = response.headers_mut();
                    headers.insert(
                        header::CONTENT_TYPE,
                        HeaderValue::from_static("application/octet-stream"),
                    );
                    headers.insert(header::CONTENT_LENGTH, HeaderValue::from(download.size));
                    headers.insert(header::CONTENT_DISPOSITION, disposition(&download.name));
                    response
                }
                Err(error) => error_response(error),
            }
        }
        Method::PUT => {
            let length = match body_length(request.headers()) {
                Ok(length) => length,
                Err(status) => return status.into_response(),
            };
            match provider
                .upload(id, ticket, length, request.into_body())
                .await
            {
                Ok(()) => StatusCode::NO_CONTENT.into_response(),
                Err(error) => error_response(error),
            }
        }
        _ => StatusCode::METHOD_NOT_ALLOWED.into_response(),
    }
}

pub(crate) fn body_length(headers: &HeaderMap) -> Result<Option<u64>, StatusCode> {
    let all = headers.get_all(header::CONTENT_LENGTH);
    let mut values = all.iter();
    let length = values
        .next()
        .map(|value| {
            value
                .to_str()
                .ok()
                .and_then(|value| value.parse().ok())
                .ok_or(StatusCode::BAD_REQUEST)
        })
        .transpose()?;
    if values.next().is_some() {
        return Err(StatusCode::BAD_REQUEST);
    }
    Ok(length)
}

pub(crate) fn error_response(error: Status) -> Response {
    let code = match error.code() {
        Code::InvalidArgument => StatusCode::BAD_REQUEST,
        Code::NotFound | Code::PermissionDenied | Code::Unauthenticated => StatusCode::NOT_FOUND,
        Code::AlreadyExists | Code::FailedPrecondition | Code::Aborted => StatusCode::CONFLICT,
        Code::ResourceExhausted => StatusCode::TOO_MANY_REQUESTS,
        Code::Unavailable | Code::Unimplemented => StatusCode::SERVICE_UNAVAILABLE,
        Code::DeadlineExceeded => StatusCode::GATEWAY_TIMEOUT,
        _ => StatusCode::INTERNAL_SERVER_ERROR,
    };
    // 正文通道不回显错误文本或用户路径，详细原因通过已鉴权的管理状态查询。
    (code, "文件传输未完成，请从节点管理界面查询实际状态").into_response()
}

pub(crate) fn valid_key(value: &str) -> bool {
    value.len() == 32
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn disposition(name: &str) -> HeaderValue {
    let mut header = String::from("attachment; filename=\"download\"; filename*=UTF-8''");
    // 拒绝提供方误传的路径、非法控制字符及过长头部。
    let name = if name.is_empty()
        || name.len() > 1024
        || matches!(name, "." | "..")
        || name.contains(['/', '\\', ':'])
        || name.chars().any(char::is_control)
    {
        "download"
    } else {
        name
    };
    for byte in name.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_') {
            header.push(char::from(byte));
        } else {
            use std::fmt::Write as _;
            let _ = write!(header, "%{byte:02X}");
        }
    }
    HeaderValue::from_str(&header).expect("encoded filename consists of ASCII")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn published_url_uses_the_configured_scheme_and_contains_only_opaque_values() {
        let grant = |ticket: &str| TransferGrant {
            id: "a".repeat(32),
            ticket: ticket.to_string(),
            expires_at_unix_seconds: 10,
        };
        assert!(grant_reply("https://localhost:1234", grant("../../secret")).is_err());
        for scheme in ["http", "https"] {
            let accepted =
                grant_reply(&format!("{scheme}://[::1]:4941/"), grant(&"b".repeat(32))).unwrap();
            assert_eq!(
                accepted.https_url,
                format!(
                    "{scheme}://[::1]:4941{ROUTE_PREFIX}/{}/{}",
                    "a".repeat(32),
                    "b".repeat(32)
                )
            );
        }
    }

    #[test]
    fn header_uses_non_executable_attachment_and_safe_disposition() {
        assert_eq!(
            disposition("测试 hi.zip").to_str().unwrap(),
            "attachment; filename=\"download\"; filename*=UTF-8''%E6%B5%8B%E8%AF%95%20hi.zip"
        );
        assert!(
            disposition("a\r\nInjected: yes")
                .to_str()
                .unwrap()
                .ends_with("''download")
        );
        assert!(
            disposition("/private/file")
                .to_str()
                .unwrap()
                .ends_with("''download")
        );
    }
}
