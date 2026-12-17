//! 本机 Docker Engine 适配。实例归属和运行代次由调用方对账。

mod images;
mod stats;
pub(crate) mod steam;
mod transport;
mod wire;

#[cfg(test)]
mod tests;

use std::{
    path::{Path, PathBuf},
    sync::{Arc, OnceLock},
    time::Duration,
};

use hyper::{Method, StatusCode};
use tokio::sync::Semaphore;

pub(crate) use stats::Stats;
pub(crate) use transport::{AttachStream, MinecraftImage};
pub(crate) use wire::{
    BindMount, ContainerInspect, CreateConfig, CreateHostConfig, Created, HostLimits, ImageSummary,
    PortBinding, ResourceCapabilities,
};
// 镜像回执的纯数据结构定义在 image 模块，使该模块的纯校验单测在非 Linux 平台也能编译。
pub(crate) use crate::image::ImageMetadata;
use wire::{ContainerListEntry, InfoReply, VersionReply};

const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_STOP_WAIT: Duration = Duration::from_secs(120);
const MIN_API: ApiVersion = ApiVersion(1, 43);
const MAX_API: ApiVersion = ApiVersion(1, 44);

type Result<T> = std::result::Result<T, EngineError>;

#[derive(Debug, thiserror::Error)]
pub(crate) enum EngineError {
    #[error("Docker 请求参数无效：{0}")]
    Invalid(String),
    #[error("Docker 请求未派发：{0}")]
    Connect(String),
    #[error("Docker 请求已尝试派发，结果未知：{0}")]
    Uncertain(String),
    // 已收到完整错误回执；不代表 Engine 在出错前没有产生副作用。
    #[error("Docker 返回 HTTP {status}：{message}")]
    Http { status: u16, message: String },
    #[error("Docker 协议或响应数据不符：{0}")]
    Protocol(String),
}

impl EngineError {
    pub(crate) fn is_not_found(&self) -> bool {
        matches!(self, Self::Http { status: 404, .. })
    }

    pub(crate) fn is_uncertain(&self) -> bool {
        matches!(self, Self::Uncertain(_))
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct EngineInfo {
    pub id: String,
    pub api_version: String,
    pub version: String,
    pub resource_capabilities: ResourceCapabilities,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct ApiVersion(u16, u16);

impl ApiVersion {
    fn parse(text: &str) -> Result<Self> {
        fn part(value: &str) -> Option<u16> {
            if value.is_empty() || !value.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            let number: u16 = value.parse().ok()?;
            (value == number.to_string()).then_some(number)
        }
        text.split_once('.')
            .and_then(|(major, minor)| Some(Self(part(major)?, part(minor)?)))
            .ok_or_else(|| EngineError::Protocol("Engine API 版本格式无效".into()))
    }
}

impl std::fmt::Display for ApiVersion {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}.{}", self.0, self.1)
    }
}

#[derive(Clone, Debug)]
pub(crate) struct Engine {
    socket: Arc<PathBuf>,
    identity: Arc<OnceLock<(ApiVersion, String)>>,
    permits: Arc<Semaphore>,
    request_timeout: Duration,
}

impl Engine {
    pub(crate) fn new(socket: impl Into<PathBuf>) -> Result<Self> {
        let socket = socket.into();
        if !socket.is_absolute() || socket.as_os_str().as_encoded_bytes().contains(&0) {
            return Err(EngineError::Invalid(
                "Engine 地址必须是本机 Unix socket 的绝对路径".into(),
            ));
        }
        Ok(Self {
            socket: Arc::new(socket),
            identity: Arc::new(OnceLock::new()),
            permits: Arc::new(Semaphore::new(16)),
            request_timeout: REQUEST_TIMEOUT,
        })
    }

    pub(crate) fn socket_path(&self) -> &Path {
        self.socket.as_path()
    }

    pub(crate) async fn probe(&self) -> Result<EngineInfo> {
        let ping = self.get("/_ping").await?;
        if ping.body.as_ref() != b"OK" {
            return Err(EngineError::Protocol("Engine /_ping 未返回 OK".into()));
        }
        let ping_api = ping
            .headers
            .get("api-version")
            .and_then(|value| value.to_str().ok())
            .ok_or_else(|| EngineError::Protocol("Engine /_ping 缺少有效 API-Version".into()))?;
        let version: VersionReply = self.get("/version").await?.decode()?;
        let server_max = ApiVersion::parse(&version.api_version)?;
        let server_min = ApiVersion::parse(&version.min_api_version)?;
        if ApiVersion::parse(ping_api)? != server_max || server_min > server_max {
            return Err(EngineError::Protocol(
                "Engine /_ping 和 /version API 版本不一致".into(),
            ));
        }
        if version.os != "linux" || version.version.trim().is_empty() {
            return Err(EngineError::Protocol(
                "Engine /version 未报告有效的 Linux Engine 版本".into(),
            ));
        }
        let selected = server_max.min(MAX_API);
        if selected < MIN_API.max(server_min) {
            return Err(EngineError::Protocol(format!(
                "Engine API {server_min}–{server_max} 与客户端 {MIN_API}–{MAX_API} 不兼容"
            )));
        }
        let info: InfoReply = self.get(&format!("/v{selected}/info")).await?.decode()?;
        if info.id.len() > 256
            || info.id.is_empty()
            || info.id.chars().any(|c| c.is_whitespace() || c.is_control())
        {
            return Err(EngineError::Protocol(
                "Engine /info 未报告有效的 Engine ID".into(),
            ));
        }
        if info.os_type != "linux" || info.server_version != version.version {
            return Err(EngineError::Protocol(
                "Engine /version 和 /info 的平台或 Engine 版本不一致".into(),
            ));
        }
        let pinned = self.identity.get_or_init(|| (selected, info.id.clone()));
        if *pinned != (selected, info.id.clone()) {
            return Err(EngineError::Protocol(
                "此 Engine 客户端的已核验 ID 或 API 版本发生变化".into(),
            ));
        }
        Ok(EngineInfo {
            id: info.id,
            api_version: selected.to_string(),
            version: version.version,
            resource_capabilities: info.resource_capabilities,
        })
    }

    pub(crate) fn pinned_identity(&self) -> Option<&str> {
        self.identity.get().map(|(_, id)| id.as_str())
    }

    pub(crate) async fn check_identity(&self) -> Result<()> {
        let path = self.path("/info")?;
        let (_, id) = self
            .identity
            .get()
            .expect("path requires a frozen identity");
        let info: InfoReply = self.get(&path).await?.decode()?;
        if info.id != *id || info.os_type != "linux" {
            return Err(EngineError::Protocol(
                "当前 socket 已不对应已核对的 Docker Engine".into(),
            ));
        }
        Ok(())
    }

    pub(crate) async fn images(&self) -> Result<Vec<ImageSummary>> {
        let images: Vec<ImageSummary> = self.get(&self.path("/images/json")?).await?.decode()?;
        if images
            .iter()
            .any(|image| !image.id.strip_prefix("sha256:").is_some_and(is_full_id))
        {
            return Err(EngineError::Protocol(
                "Engine 镜像列表包含无效的完整镜像 ID".into(),
            ));
        }
        Ok(images)
    }

    pub(crate) async fn inspect(&self, id: &str) -> Result<ContainerInspect> {
        require_id(id)?;
        let inspect: wire::InspectReply = self
            .get(&self.path(&format!("/containers/{id}/json"))?)
            .await?
            .decode()?;
        if inspect.id != id {
            return Err(EngineError::Protocol(
                "Engine Inspect 返回的完整容器 ID 与请求不符".into(),
            ));
        }
        Ok(inspect.into())
    }

    pub(crate) async fn find_by_label(&self, key: &str, value: &str) -> Result<Vec<String>> {
        if key.is_empty()
            || key.contains('=')
            || key.chars().any(char::is_control)
            || value.chars().any(char::is_control)
            || key.len().saturating_add(value.len()) > 2048
        {
            return Err(EngineError::Invalid("容器标签筛选参数无效".into()));
        }
        let filter = serde_json::json!({"label": [format!("{key}={value}")]});
        let path = self.path(&format!(
            "/containers/json?all=true&filters={}",
            query_value(&filter.to_string())
        ))?;
        let containers: Vec<ContainerListEntry> = self.get(&path).await?.decode()?;
        let mut ids = Vec::with_capacity(containers.len());
        for container in containers {
            if !is_full_id(&container.id)
                || container.labels.get(key).map(String::as_str) != Some(value)
            {
                return Err(EngineError::Protocol(
                    "Engine 标签筛选返回了非完整 ID 或不匹配标签的容器".into(),
                ));
            }
            ids.push(container.id);
        }
        Ok(ids)
    }

    pub(crate) async fn create(&self, name: &str, config: &CreateConfig) -> Result<Created> {
        self.create_request(name, &wire::CreateRequest::from(config))
            .await
    }

    async fn create_request(&self, name: &str, config: &impl serde::Serialize) -> Result<Created> {
        if name.is_empty() || name.len() > 255 || name.chars().any(char::is_control) {
            return Err(EngineError::Invalid(
                "容器名称为空、过长或含控制字符".into(),
            ));
        }
        let path = self.path(&format!("/containers/create?name={}", query_value(name)))?;
        let body = transport::encode_json(config)?;
        let reply: Created = self
            .request(
                Method::POST,
                &path,
                Some(body),
                StatusCode::CREATED,
                self.request_timeout,
            )
            .await?
            .decode()
            .map_err(|err| EngineError::Uncertain(err.to_string()))?;
        if !is_full_id(&reply.id) {
            return Err(EngineError::Uncertain(
                "Engine 创建回执未返回完整容器 ID".into(),
            ));
        }
        Ok(reply)
    }

    pub(crate) async fn stats(&self, id: &str) -> Result<Stats> {
        require_id(id)?;
        // Engine 的 one-shot 直取路径可能缺 ID、宿主 CPU 或网络；关闭流仍只返回一个采样包。
        let path = self.path(&format!("/containers/{id}/stats?stream=false"))?;
        let stats: Stats = self.get(&path).await?.decode()?;
        if stats.id.as_deref() != Some(id) {
            return Err(EngineError::Protocol(
                "Engine stats 未报告与请求一致的完整容器 ID".into(),
            ));
        }
        Ok(stats)
    }

    pub(crate) async fn start(&self, id: &str) -> Result<()> {
        self.empty(
            Method::POST,
            id,
            "/start",
            StatusCode::NO_CONTENT,
            self.request_timeout,
        )
        .await
    }

    pub(crate) async fn stop(&self, id: &str, timeout_secs: u32) -> Result<()> {
        let budget =
            (Duration::from_secs(timeout_secs.into()) + self.request_timeout).min(MAX_STOP_WAIT);
        self.empty(
            Method::POST,
            id,
            &format!("/stop?t={timeout_secs}"),
            StatusCode::NO_CONTENT,
            budget,
        )
        .await
    }

    pub(crate) async fn kill(&self, id: &str) -> Result<()> {
        self.empty(
            Method::POST,
            id,
            "/kill?signal=SIGKILL",
            StatusCode::NO_CONTENT,
            self.request_timeout,
        )
        .await
    }

    pub(crate) async fn delete(&self, id: &str) -> Result<()> {
        self.empty(
            Method::DELETE,
            id,
            "?force=false&v=false",
            StatusCode::NO_CONTENT,
            self.request_timeout,
        )
        .await
    }

    /// 删除一次性助手容器并回收它的匿名卷。助手只带显式绑定挂载，`v=true` 碰不到实例数据；
    /// 实例容器仍用 [`Self::delete`]，绝不回收用户卷。
    pub(crate) async fn delete_helper(&self, id: &str) -> Result<()> {
        self.empty(
            Method::DELETE,
            id,
            "?force=false&v=true",
            StatusCode::NO_CONTENT,
            self.request_timeout,
        )
        .await
    }

    pub(crate) async fn resize(&self, id: &str, rows: u16, cols: u16) -> Result<()> {
        self.empty(
            Method::POST,
            id,
            &format!("/resize?h={rows}&w={cols}"),
            StatusCode::OK,
            self.request_timeout,
        )
        .await
    }

    pub(crate) async fn attach(&self, id: &str, stdin: bool) -> Result<AttachStream> {
        require_id(id)?;
        let path = self.path(&format!(
            "/containers/{id}/attach?stream=true&logs=false&stdin={stdin}&stdout=true&stderr=true"
        ))?;
        self.upgrade(&path).await
    }

    /// 只读已发生事件。保留纳秒小数，不把同秒开始的前后两代合并。
    pub(crate) async fn launch_events(
        &self,
        id: &str,
        since: u64,
        until: u64,
    ) -> Result<Vec<crate::launch_events::Event>> {
        require_id(id)?;
        let stamp = |ns: u64| format!("{}.{:09}", ns / 1_000_000_000, ns % 1_000_000_000);
        let filters = serde_json::json!({"type":["container"],"container":[id],"event":["attach","start","die","restart","destroy"]});
        let path = self.path(&format!(
            "/events?since={}&until={}&filters={}",
            stamp(since),
            stamp(until),
            query_value(&filters.to_string())
        ))?;
        let response = self.get(&path).await?;
        crate::launch_events::decode(&response.body, id, since, until)
            .ok_or_else(|| EngineError::Protocol("容器启动事件的身份、顺序或时间不可信".into()))
    }

    fn path(&self, suffix: &str) -> Result<String> {
        let (api, _) = self
            .identity
            .get()
            .ok_or_else(|| EngineError::Connect("未完成本机 Engine 身份探测".into()))?;
        Ok(format!("/v{api}{suffix}"))
    }

    async fn get(&self, path: &str) -> Result<transport::Reply> {
        self.request(
            Method::GET,
            path,
            None,
            StatusCode::OK,
            self.request_timeout,
        )
        .await
    }

    async fn empty(
        &self,
        method: Method,
        id: &str,
        suffix: &str,
        expected: StatusCode,
        budget: Duration,
    ) -> Result<()> {
        require_id(id)?;
        let path = self.path(&format!("/containers/{id}{suffix}"))?;
        self.request(method, &path, None, expected, budget).await?;
        Ok(())
    }
}

fn is_full_id(id: &str) -> bool {
    id.len() == 64
        && id
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn require_id(id: &str) -> Result<()> {
    // Docker 接受名称和短 ID；这两类引用都不适合向已核对的实例派发操作。
    if is_full_id(id) {
        Ok(())
    } else {
        Err(EngineError::Invalid(
            "此操作只接受 64 位小写十六进制容器 ID".into(),
        ))
    }
}

fn query_value(raw: &str) -> String {
    use std::fmt::Write;
    let mut encoded = String::with_capacity(raw.len());
    for byte in raw.bytes() {
        if byte.is_ascii_alphanumeric() || b"-._~".contains(&byte) {
            encoded.push(char::from(byte));
        } else {
            write!(encoded, "%{byte:02X}").expect("writing to String cannot fail");
        }
    }
    encoded
}
