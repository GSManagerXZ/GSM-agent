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

/// Minecraft helper 要使用的镜像：项目镜像按准确标签核实；没有部署记录的实例按其
/// 容器实际使用的完整镜像 ID 核实，不要求属于项目仓库或 linux/amd64。
#[derive(Clone, Copy)]
pub(crate) enum MinecraftImage<'a> {
    Reference(&'a str),
    Id(&'a str),
}

impl MinecraftImage<'_> {
    fn path(&self) -> &str {
        match self {
            Self::Reference(reference) => reference,
            Self::Id(id) => id,
        }
    }
}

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

    pub(super) async fn pull_stream(
        &self,
        path: &str,
        ctx: &gsm_plugin_sdk::TaskContext,
        request: &crate::image::Pull,
    ) -> Result<()> {
        let req = build(Method::POST, path, None, false)?;
        let task = ctx
            .task_id
            .as_ref()
            .ok_or_else(|| EngineError::Invalid("缺少宿主拉取任务".into()))?;
        self.exchange(
            Duration::from_secs(7200),
            move |mut sender, deadline| async move {
                if let Some(expected) = request.engine_id.as_deref() {
                    // 同一 HTTP 连接核实后才写，避免两次连接之间 socket 更换造成误更新。
                    tokio::time::timeout(self.request_timeout, async {
                        let mut probe = build(Method::GET, &self.path("/info")?, None, false)?;
                        probe.headers_mut().remove(header::CONNECTION);
                        let res = sender.send_request(probe).await.map_err(|_| {
                            EngineError::Connect("更新前无法确认目标 Engine，请重新探测".into())
                        })?;
                        if res.status() != StatusCode::OK {
                            return Err(EngineError::Protocol("更新前 Engine 探测失败".into()));
                        }
                        let bytes = collect(res.into_body(), RESPONSE_BODY_LIMIT).await?;
                        let info = serde_json::from_slice(&bytes).map_err(|_| {
                            EngineError::Protocol("更新前 Engine 身份回执无效".into())
                        })?;
                        crate::image::check_engine(&info, expected)
                            .map_err(|e| EngineError::Protocol(e.into()))?;
                        sender.ready().await.map_err(|_| {
                            EngineError::Connect("更新前与目标 Engine 的连接已关闭，未拉取".into())
                        })
                    })
                    .await
                    .map_err(|_| EngineError::Connect("更新前核对 Engine 超时，未拉取".into()))??;
                }
                let response = send(&mut sender, req).await?;
                if response.status() != StatusCode::OK {
                    return Err(match status_error(response, true, deadline).await {
                        EngineError::Http { status, message } => EngineError::Http {
                            status,
                            message: crate::image::failure(&message).into(),
                        },
                        other => other,
                    });
                }
                let mut body = response.into_body();
                let mut line = Vec::new();
                let mut progress = crate::image::Progress::default();
                let mut last = None;
                while let Some(frame) = body.frame().await {
                    let frame = frame.map_err(|_| {
                        EngineError::Uncertain("拉取流中断，请先核对本地标签，不要重发".into())
                    })?;
                    let Some(data) = frame.data_ref() else {
                        continue;
                    };
                    for piece in data.split_inclusive(|&c| c == b'\n') {
                        if line.len() + piece.len() > 65536 {
                            return Err(EngineError::Uncertain("拉取回执过长，已断开".into()));
                        }
                        line.extend_from_slice(piece);
                        if piece.last() != Some(&b'\n') {
                            continue;
                        }
                        let phase = progress.event(&line, request.update).map_err(|e| match e {
                            crate::image::FrameError::Failed(s) => EngineError::Protocol(s.into()),
                            crate::image::FrameError::Uncertain(s) => EngineError::Uncertain(
                                format!("{s}，请核对原任务与本地标签，不要重发"),
                            ),
                        })?;
                        line.clear();
                        if last.is_none_or(|at: Instant| at.elapsed() >= Duration::from_millis(300))
                            || progress.complete
                        {
                            let _ = ctx
                                .tasks
                                .report_progress(
                                    task,
                                    gsm_plugin_sdk::TaskProgress {
                                        phase: phase.into(),
                                        bytes_transferred: progress.bytes,
                                        total_bytes: None,
                                        bytes_per_second: None,
                                    },
                                )
                                .await;
                            last = Some(Instant::now());
                        }
                    }
                }
                if !line.is_empty() || !progress.complete {
                    return Err(EngineError::Uncertain(
                        "Engine 未返回完整拉取终态，请核对镜像，不要重发".into(),
                    ));
                }
                Ok(())
            },
        )
        .await
    }

    pub(crate) async fn remove_image<'a>(
        &self,
        request: &crate::image::Remove,
        configurations: impl Iterator<Item = &'a str> + Send,
    ) -> Result<serde_json::Value> {
        use super::query_value;
        use crate::image;
        use serde_json::{Value, json};

        let preflight = |code: &str| EngineError::Protocol(code.into());
        let unknown = || EngineError::Uncertain(image::UNKNOWN.into());
        let target = request.tag();
        let escaped = query_value(&target);
        let info = self.path("/info")?;
        let containers_path = self.path("/containers/json?all=1")?;
        let inspect = self.path(&format!("/images/{escaped}/json"))?;
        let inspect_id = self.path(&format!(
            "/images/{}/json",
            query_value(&request.expected_image_id)
        ))?;
        let deletion = self.path(&format!("/images/{escaped}?force=false&noprune=true"))?;
        let result = self.exchange(Duration::from_secs(60), |mut sender, _| async move {
            let others = tokio::time::timeout(self.request_timeout, async {
                let info = keepalive_json(&mut sender, &info).await
                    .map_err(|_| preflight(image::ENGINE_CHANGED))?
                    .ok_or_else(|| preflight(image::ENGINE_CHANGED))?;
                image::check_engine(&info, &request.engine_id).map_err(preflight)?;
                let containers: Vec<Value> = keepalive_json(&mut sender, &containers_path).await
                    .map_err(|_| preflight(image::UNAVAILABLE))?
                    .ok_or_else(|| preflight(image::UNAVAILABLE))?;
                // 最后核对所选准确标签；同一连接避免连接到替换后的 Engine。
                let prior: Value = keepalive_json(&mut sender, &inspect).await
                    .map_err(|_| preflight(image::UNAVAILABLE))?
                    .ok_or_else(|| preflight(image::MISSING))?;
                let tags = image::verified_tags(&prior).map_err(preflight)?;
                if !tags.contains(&target) || prior["Id"] != request.expected_image_id {
                    return Err(preflight(image::CHANGED));
                }
                if image::container_uses(&containers, &request.expected_image_id).map_err(preflight)?
                    || configurations.into_iter().any(|cfg| image::configuration_uses(cfg, request, &prior, &tags))
                {
                    return Err(preflight(image::IN_USE));
                }
                sender.ready().await.map_err(|_| preflight(image::UNAVAILABLE))?;
                Ok(tags.into_iter().filter(|tag| tag != &target).collect::<Vec<_>>())
            }).await.map_err(|_| preflight(image::UNAVAILABLE))??;

            let mut deletion = build(Method::DELETE, &deletion, None, false)?;
            deletion.headers_mut().remove(header::CONNECTION);
            let answer = send(&mut sender, deletion).await.map_err(|_| unknown())?;
            let status = answer.status();
            let bytes = collect(answer.into_body(), RESPONSE_BODY_LIMIT).await.map_err(|_| unknown())?;
            let current: Option<Value> = keepalive_json(&mut sender, &inspect).await.map_err(|_| unknown())?;
            if status == StatusCode::CONFLICT && current.as_ref().is_some_and(|current| {
                current["Id"] == request.expected_image_id && image::verified_tags(current).is_ok_and(|tags| tags.contains(&target) && others.iter().all(|tag| tags.contains(tag)))
            }) {
                return Err(preflight(image::IN_USE));
            }
            let removed = status == StatusCode::OK
                && serde_json::from_slice::<Vec<Value>>(&bytes).is_ok_and(|reply| image::verify_removed_receipt(&reply, request, &others));
            if !removed || current.is_some() {
                return Err(unknown());
            }
            if !others.is_empty() {
                let same_image: Value = keepalive_json(&mut sender, &inspect_id).await.map_err(|_| unknown())?
                    .ok_or_else(unknown)?;
                let tags = image::verified_tags(&same_image).map_err(|_| unknown())?;
                if same_image["Id"] != request.expected_image_id || tags.contains(&target)
                    || !others.iter().all(|tag| tags.contains(tag))
                {
                    return Err(unknown());
                }
            }
            Ok(json!({"reference":request.reference,"engineId":request.engine_id,"id":request.expected_image_id,"removed":true}))
        }).await;
        match result {
            Err(EngineError::Connect(_)) => Err(preflight(image::UNAVAILABLE)),
            Err(EngineError::Uncertain(_)) => Err(unknown()),
            other => other,
        }
    }

    /// 只读查询本地镜像的元数据；镜像不存在时返回 `None`。
    pub(crate) async fn image_metadata(
        &self,
        reference: &str,
    ) -> Result<Option<super::ImageMetadata>> {
        let path = self.path(&format!("/images/{}/json", super::query_value(reference)))?;
        self.exchange(self.request_timeout, |mut sender, _deadline| async move {
            keepalive_json(&mut sender, &path).await
        })
        .await
    }

    pub(crate) async fn inspect_tag(&self, reference: &str) -> Result<Option<serde_json::Value>> {
        self.minecraft_check(MinecraftImage::Reference(reference), None)
            .await
    }

    pub(crate) async fn create_minecraft(
        &self,
        name: &str,
        image: MinecraftImage<'_>,
        wire: &serde_json::Value,
    ) -> Result<super::Created> {
        let expected = wire["Image"]
            .as_str()
            .filter(|id| crate::image::digest(id))
            .ok_or_else(|| EngineError::Invalid("需要完整镜像 ID".into()))?;
        let path = self.path(&format!(
            "/containers/create?name={}",
            super::query_value(name)
        ))?;
        let request = build(Method::POST, &path, Some(encode_json(wire)?), false)?;
        let response = self
            .minecraft_check(image, Some((expected, request)))
            .await?
            .ok_or_else(|| EngineError::Connect(crate::steam_helper::minecraft::CHANGED.into()))?;
        let created: super::Created = serde_json::from_value(response)
            .map_err(|_| EngineError::Uncertain("Engine 创建回执无效".into()))?;
        if !super::is_full_id(&created.id) {
            return Err(EngineError::Uncertain(
                "Engine 创建回执缺少完整容器 ID".into(),
            ));
        }
        Ok(created)
    }

    async fn minecraft_check(
        &self,
        selector: MinecraftImage<'_>,
        create: Option<(&str, WireRequest)>,
    ) -> Result<Option<serde_json::Value>> {
        use crate::{image, steam_helper::minecraft};
        let info = self.path("/info")?;
        let inspect = self.path(&format!(
            "/images/{}/json",
            super::query_value(selector.path())
        ))?;
        let expected_engine = self
            .pinned_identity()
            .ok_or_else(|| EngineError::Connect(minecraft::UNAVAILABLE.into()))?;
        self.exchange(self.request_timeout, |mut sender, deadline| async move {
            let info = keepalive_json(&mut sender, &info)
                .await
                .map_err(|_| EngineError::Connect(minecraft::UNAVAILABLE.into()))?
                .ok_or_else(|| EngineError::Connect(minecraft::UNAVAILABLE.into()))?;
            image::check_engine(&info, expected_engine)
                .map_err(|_| EngineError::Connect(minecraft::CHANGED.into()))?;
            let reply = keepalive_json(&mut sender, &inspect)
                .await
                .map_err(|_| EngineError::Connect(minecraft::UNAVAILABLE.into()))?;
            let Some(reply) = reply else {
                return Ok(None);
            };
            let verified = match selector {
                MinecraftImage::Reference(reference) => image::inspect(reference, &reply),
                MinecraftImage::Id(id) => image::inspect_id(id, &reply),
            }
            .map_err(|reason| {
                if create.is_some() {
                    EngineError::Connect(minecraft::UNAVAILABLE.into())
                } else {
                    EngineError::Protocol(reason.into())
                }
            })?;
            if let Some((expected, request)) = create {
                // 在同一连接核验准确标签或完整 ID 后创建，套接字换代不会把挂载提交到另一 Engine。
                if verified["id"] != expected {
                    return Ok(None);
                }
                sender
                    .ready()
                    .await
                    .map_err(|_| EngineError::Connect(minecraft::UNAVAILABLE.into()))?;
                let response = send(&mut sender, request).await?;
                if response.status() != StatusCode::CREATED {
                    return Err(status_error(response, true, deadline).await);
                }
                let reply = collect(response.into_body(), RESPONSE_BODY_LIMIT)
                    .await
                    .map_err(|_| {
                        EngineError::Uncertain("未读完 Minecraft helper 的创建回执".into())
                    })?;
                return serde_json::from_slice(&reply)
                    .map(Some)
                    .map_err(|_| EngineError::Uncertain("Minecraft helper 创建回执无效".into()));
            }
            Ok(Some(verified))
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

async fn keepalive_json<T: DeserializeOwned>(sender: &mut Sender, path: &str) -> Result<Option<T>> {
    let mut query = build(Method::GET, path, None, false)?;
    query.headers_mut().remove(header::CONNECTION);
    let reply = send(sender, query).await?;
    let status = reply.status();
    let bytes = collect(reply.into_body(), RESPONSE_BODY_LIMIT).await?;
    match status {
        StatusCode::NOT_FOUND
            if serde_json::from_slice::<serde_json::Value>(&bytes).is_ok_and(|reply| {
                reply["message"]
                    .as_str()
                    .is_some_and(|message| !message.is_empty())
            }) =>
        {
            Ok(None)
        }
        StatusCode::OK => serde_json::from_slice(&bytes)
            .map(Some)
            .map_err(|_| EngineError::Protocol("Engine 清单格式无效".into())),
        _ => Err(EngineError::Protocol("Engine 未返回所需清单".into())),
    }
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
