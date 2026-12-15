use gsm_plugin_sdk::{BridgeError, BridgeMessage, CallCode, CallError, Object, TaskProgress};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::Value;
use std::{num::NonZeroU64, path::PathBuf};

pub const CHUNK_BYTES: usize = 64 * 1024;
pub const BUFFERED_BYTES: usize = 1024 * 1024;
pub const SHORT_TIMEOUT_MS: u64 = 5000;

#[derive(thiserror::Error, Debug)]
pub enum NetworkError {
    #[error("参数无效：{0}")]
    Invalid(&'static str),
    #[error("需要在已领取的持久任务内调用此操作")]
    TaskRequired,
    #[error("联网插件响应不符合协议：{0}")]
    Protocol(&'static str),
    #[error("{code}：{message}")]
    Bridge { code: String, message: String },
    #[error("远端返回 HTTP {0}")]
    Status(u16),
    #[error("响应超过本次调用的正文上限")]
    Limit,
    #[error("{operation}失败：{source}")]
    File {
        operation: &'static str,
        #[source]
        source: std::io::Error,
    },
    #[error("传输长度或摘要不匹配：{0}")]
    Integrity(&'static str),
    #[error("传输任务进度上报失败：{0}")]
    Progress(String),
}

impl From<BridgeError> for NetworkError {
    fn from(e: BridgeError) -> Self {
        Self::Bridge {
            code: e.code,
            message: e.message,
        }
    }
}

impl From<NetworkError> for CallError {
    fn from(e: NetworkError) -> Self {
        let code = match &e {
            NetworkError::Invalid(_) | NetworkError::TaskRequired => CallCode::InvalidArgument,
            NetworkError::Limit => CallCode::ResourceExhausted,
            NetworkError::Bridge { code, .. } => match code.as_str() {
                "outcomeUnknown" => CallCode::OutcomeUnknown,
                "invalidArgument" | "invalid_argument" => CallCode::InvalidArgument,
                "resourceExhausted" | "resource_exhausted" => CallCode::ResourceExhausted,
                "unavailable" | "missing" | "disabled" | "notReady" | "incompatible" => {
                    CallCode::Unavailable
                }
                _ => CallCode::Internal,
            },
            _ => CallCode::Internal,
        };
        CallError {
            code,
            message: e.to_string(),
        }
    }
}

impl NetworkError {
    pub(crate) fn io(operation: &'static str, source: std::io::Error) -> Self {
        Self::File { operation, source }
    }

    pub(crate) fn unknown(message: &'static str) -> Self {
        Self::Bridge {
            code: "outcomeUnknown".into(),
            message: message.into(),
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Field {
    pub name: String,
    pub value: String,
}

impl Field {
    pub fn new(name: impl Into<String>, value: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            value: value.into(),
        }
    }
}

#[derive(Clone, Copy, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Protocol {
    #[default]
    Auto,
    Http1,
    Http2,
    H2c,
    Http3,
    /// 显式选择此下载模式；旧出站插件会拒绝未知协议而非忽略限制。
    #[serde(rename = "publicHttps")]
    PublicHttps,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RequestOptions {
    pub url: String,
    pub user_agent: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub headers: Vec<Field>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub query: Option<Vec<Field>>,
    #[serde(default)]
    pub protocol: Protocol,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<NonZeroU64>,
}

impl RequestOptions {
    pub fn new(url: impl Into<String>, user_agent: impl Into<String>) -> Self {
        Self {
            url: url.into(),
            user_agent: user_agent.into(),
            headers: vec![],
            query: None,
            protocol: Protocol::Auto,
            timeout_ms: None,
        }
    }
}

#[derive(Clone)]
pub struct DownloadOptions {
    pub request: RequestOptions,
    pub destination: PathBuf,
    pub overwrite: bool,
    pub sha256: Option<[u8; 32]>,
    pub max_bytes_per_second: Option<NonZeroU64>,
}

impl DownloadOptions {
    pub fn new(request: RequestOptions, destination: impl Into<PathBuf>) -> Self {
        Self {
            request,
            destination: destination.into(),
            overwrite: false,
            sha256: None,
            max_bytes_per_second: None,
        }
    }
}

#[derive(Clone, Copy, Default, Serialize, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum UploadMethod {
    Post,
    #[default]
    Put,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Multipart {
    pub field_name: String,
    pub file_name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content_type: Option<String>,
}

#[derive(Clone)]
pub struct UploadOptions {
    pub request: RequestOptions,
    pub source: PathBuf,
    pub method: UploadMethod,
    pub multipart: Option<Multipart>,
    pub max_bytes_per_second: Option<NonZeroU64>,
}

impl UploadOptions {
    pub fn new(request: RequestOptions, source: impl Into<PathBuf>) -> Self {
        Self {
            request,
            source: source.into(),
            method: UploadMethod::Put,
            multipart: None,
            max_bytes_per_second: None,
        }
    }
}

#[derive(Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResponseHead {
    pub status: u16,
    pub protocol: String,
    pub headers: Vec<Field>,
    pub content_length: Option<u64>,
}

impl ResponseHead {
    pub fn is_success(&self) -> bool {
        (200..300).contains(&self.status)
    }
}

pub struct Response {
    pub head: ResponseHead,
    pub body: Vec<u8>,
    pub trailers: Vec<Field>,
}

pub struct TransferResult {
    pub response: ResponseHead,
    pub bytes_transferred: u64,
    pub sha256: Option<String>,
}

pub(crate) fn params(options: RequestOptions) -> Result<Object, NetworkError> {
    if options.url.is_empty() || options.user_agent.trim().is_empty() {
        return Err(NetworkError::Invalid("必须声明 URL 与 User-Agent"));
    }
    encoded(&options)
}

pub(crate) fn encode(value: &impl Serialize) -> Result<Value, NetworkError> {
    serde_json::to_value(value).map_err(|_| NetworkError::Invalid("参数不可编码"))
}

pub(crate) fn encoded(value: &impl Serialize) -> Result<Object, NetworkError> {
    match encode(value)? {
        Value::Object(fields) => Ok(fields),
        _ => Err(NetworkError::Invalid("参数必须是对象")),
    }
}

pub(crate) fn kind(event: &Object) -> Option<&str> {
    event.get("type").and_then(Value::as_str)
}

pub(crate) fn decode<T: DeserializeOwned>(
    event: Object,
    error: &'static str,
) -> Result<T, NetworkError> {
    serde_json::from_value(Value::Object(event)).map_err(|_| NetworkError::Protocol(error))
}

pub(crate) fn head(message: Option<BridgeMessage>) -> Result<ResponseHead, NetworkError> {
    match message {
        Some(BridgeMessage::Event(event)) if kind(&event) == Some("headers") => {
            let head: ResponseHead = decode(event, "响应头无效")?;
            if !(100..600).contains(&head.status) {
                return Err(NetworkError::Protocol("HTTP 状态无效"));
            }
            Ok(head)
        }
        _ => Err(NetworkError::Protocol("没有收到响应头")),
    }
}

pub(crate) fn progress(event: Object) -> Result<TaskProgress, NetworkError> {
    decode(event, "传输进度无效")
}
