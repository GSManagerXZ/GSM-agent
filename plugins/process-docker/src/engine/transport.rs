use std::{future::Future, io, time::Duration};

use bytes::{Bytes, BytesMut};
use http_body_util::{BodyExt, Full, Limited};
use hyper::{
    HeaderMap, Method, Request, Response, StatusCode, body::Incoming, client::conn::http1, header,
};
use hyper_util::rt::TokioIo;
use serde::{Serialize, de::DeserializeOwned};
use tokio::{
    net::UnixStream,
    time::{Instant, timeout_at},
};

use super::{Engine, EngineError, Result};

pub(crate) type AttachStream = TokioIo<hyper::upgrade::Upgraded>;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(2);
const REQUEST_BODY_LIMIT: usize = 1024 * 1024;
const RESPONSE_BODY_LIMIT: usize = 8 * 1024 * 1024;
const ERROR_BODY_LIMIT: usize = 16 * 1024;
const HTTP_BUFFER_LIMIT: usize = 32 * 1024;
const HEADER_COUNT_LIMIT: usize = 48;

type Sender = http1::SendRequest<Full<Bytes>>;
type Connection = http1::Connection<TokioIo<UnixStream>, Full<Bytes>>;

type WireRequest = Request<Full<Bytes>>;

pub(super) struct Reply {
    pub(super) headers: HeaderMap,
    pub(super) body: Bytes,
}

impl Reply {
    pub(super) fn decode<T: DeserializeOwned>(&self) -> Result<T> {
        serde_json::from_slice(&self.body)
            .map_err(|err| EngineError::Protocol(format!("Engine JSON 无法解码：{err}")))
    }
}

impl Engine {
    pub(super) async fn request(
        &self,
        method: Method,
        path: &str,
        body: Option<Bytes>,
        expected: StatusCode,
        budget: Duration,
    ) -> Result<Reply> {
        let write = method != Method::GET;
        let req = build(method, path, body, false)?;
        self.exchange(budget, move |mut sender, deadline| async move {
            let res = send(&mut sender, req).await?;
            let status = res.status();
            if status != expected {
                return Err(status_error(res, write, deadline).await);
            }
            let (parts, body) = res.into_parts();
            let bytes = collect(body, RESPONSE_BODY_LIMIT).await?;
            Ok(Reply {
                headers: parts.headers,
                body: bytes,
            })
        })
        .await
    }

    pub(super) async fn upgrade(&self, path: &str) -> Result<AttachStream> {
        let req = build(Method::POST, path, None, true)?;
        self.exchange(
            self.request_timeout,
            move |mut sender, deadline| async move {
                let mut res = send(&mut sender, req).await?;
                if res.status() != StatusCode::SWITCHING_PROTOCOLS {
                    return Err(status_error(res, true, deadline).await);
                }
                if !contains_token(res.headers(), header::CONNECTION, "upgrade")
                    || !contains_token(res.headers(), header::UPGRADE, "tcp")
                    || res
                        .headers()
                        .get(header::CONTENT_TYPE)
                        .and_then(|value| value.to_str().ok())
                        != Some("application/vnd.docker.raw-stream")
                    || res.headers().contains_key(header::TRANSFER_ENCODING)
                    || res.headers().contains_key(header::CONTENT_LENGTH)
                {
                    return Err(EngineError::Protocol(
                        "Engine attach 未返回合法的 Docker 原始 TTY 升级响应".into(),
                    ));
                }
                // 由 Hyper 接管升级：其 Upgraded 会首先交还同一帧中预读的 TTY 字节。
                hyper::upgrade::on(&mut res)
                    .await
                    .map(TokioIo::new)
                    .map_err(|err| EngineError::Uncertain(format!("Docker TTY 升级失败：{err}")))
            },
        )
        .await
    }

    async fn exchange<T, F, Fut>(&self, budget: Duration, handle: F) -> Result<T>
    where
        F: FnOnce(Sender, Instant) -> Fut,
        Fut: Future<Output = Result<T>>,
    {
        let deadline = Instant::now() + budget;
        let connect_deadline = deadline.min(Instant::now() + CONNECT_TIMEOUT);
        let (_permit, sender, connection) = timeout_at(connect_deadline, async {
            let permit = self
                .permits
                .acquire()
                .await
                .map_err(|err| EngineError::Connect(err.to_string()))?;
            let io = UnixStream::connect(self.socket_path())
                .await
                .map_err(|err| {
                    EngineError::Connect(format!("无法连接 Engine Unix socket：{err}"))
                })?;
            let (sender, connection): (Sender, Connection) = http1::Builder::new()
                .max_headers(HEADER_COUNT_LIMIT)
                .max_header_size(HTTP_BUFFER_LIMIT)
                .max_buf_size(HTTP_BUFFER_LIMIT)
                .handshake(TokioIo::new(io))
                .await
                .map_err(|err| EngineError::Connect(format!("HTTP 初始化失败：{err}")))?;
            Ok::<_, EngineError>((permit, sender, connection))
        })
        .await
        .map_err(|_| EngineError::Connect("等待 Engine Unix socket 连接超时".into()))??;

        // 同一 future 驱动请求和连接；取消或超时时不留后台任务或半开的 HTTP socket。
        let flow = async {
            let response = handle(sender, deadline);
            let driver = connection.with_upgrades();
            tokio::pin!(response, driver);
            tokio::select! {
                biased;
                result = &mut response => result,
                _ = &mut driver => response.await,
            }
        };
        timeout_at(deadline, flow)
            .await
            .map_err(|_| EngineError::Uncertain("等待 Engine HTTP 回执超时".into()))?
    }
}

fn build(method: Method, path: &str, body: Option<Bytes>, upgrade: bool) -> Result<WireRequest> {
    // 只使用客户端生成的 origin-form 目标，不接收调用方给出的任意 URL 或 header。
    if !path.starts_with('/')
        || path.starts_with("//")
        || path.len() > 8192
        || path
            .bytes()
            .any(|b| b <= b' ' || b >= 127 || b == b'#' || b == b'\\')
    {
        return Err(EngineError::Invalid("HTTP 请求目标无效".into()));
    }
    let mut req = Request::builder()
        .method(method)
        .uri(path)
        .header(header::HOST, "localhost");
    if upgrade {
        req = req
            .header(header::CONNECTION, "Upgrade")
            .header(header::UPGRADE, "tcp");
    } else {
        req = req.header(header::CONNECTION, "close");
    }
    if body.is_some() {
        req = req.header(header::CONTENT_TYPE, "application/json");
    }
    req.body(Full::new(body.unwrap_or_default()))
        .map_err(|err| EngineError::Invalid(format!("HTTP 请求无法编码：{err}")))
}

async fn send(sender: &mut Sender, req: WireRequest) -> Result<Response<Incoming>> {
    sender
        .send_request(req)
        .await
        .map_err(|err| EngineError::Uncertain(format!("Engine HTTP 请求或响应中断：{err}")))
}

fn contains_token(headers: &HeaderMap, name: header::HeaderName, expected: &str) -> bool {
    headers
        .get_all(name)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .any(|value| value.trim().eq_ignore_ascii_case(expected))
}

async fn status_error(response: Response<Incoming>, write: bool, deadline: Instant) -> EngineError {
    let status = response.status();
    // 非预期的成功码可能已产生副作用，不能作为失败重放。
    if status.is_success() || status.is_informational() {
        let message = format!("Engine 返回非预期的 HTTP {status}");
        return if write {
            EngineError::Uncertain(message)
        } else {
            EngineError::Protocol(message)
        };
    }
    let message = match timeout_at(deadline, collect(response.into_body(), ERROR_BODY_LIMIT)).await
    {
        Ok(Ok(body)) => {
            #[derive(serde::Deserialize)]
            struct ErrorBody {
                message: String,
            }
            let text = serde_json::from_slice::<ErrorBody>(&body)
                .map(|body| body.message)
                .unwrap_or_else(|_| String::from_utf8_lossy(&body).into_owned());
            let text: String = text
                .chars()
                .take(1024)
                .map(|ch| if ch.is_control() { ' ' } else { ch })
                .collect();
            if text.trim().is_empty() {
                "无错误详情".into()
            } else {
                text
            }
        }
        Ok(Err(err)) => {
            return EngineError::Uncertain(format!(
                "已收到 Engine HTTP {status}，但错误回执不完整：{err}"
            ));
        }
        Err(_) => {
            return EngineError::Uncertain(format!(
                "已收到 Engine HTTP {status}，但等待错误回执正文超时"
            ));
        }
    };
    EngineError::Http {
        status: status.as_u16(),
        message,
    }
}

async fn collect(body: Incoming, limit: usize) -> Result<Bytes> {
    use hyper::body::Body;
    if body.size_hint().lower() > limit as u64 {
        return Err(EngineError::Uncertain(format!(
            "Engine HTTP 声明的响应体超过 {limit} 字节限制"
        )));
    }
    Limited::new(body, limit)
        .collect()
        .await
        .map(|body| body.to_bytes())
        .map_err(|err| {
            EngineError::Uncertain(format!(
                "Engine HTTP 响应体中断或超过 {limit} 字节限制：{err}"
            ))
        })
}

pub(super) fn encode_json(value: &impl Serialize) -> Result<Bytes> {
    struct Buffer(BytesMut);
    impl io::Write for Buffer {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            if bytes.len() > REQUEST_BODY_LIMIT - self.0.len() {
                return Err(io::Error::other("Docker create 请求体超过上限"));
            }
            self.0.extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    let mut body = Buffer(BytesMut::new());
    serde_json::to_writer(&mut body, value)
        .map_err(|err| EngineError::Invalid(format!("Engine JSON 请求无法编码：{err}")))?;
    Ok(body.0.freeze())
}
