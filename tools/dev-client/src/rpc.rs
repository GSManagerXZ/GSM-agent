use std::{
    borrow::Cow,
    collections::BTreeMap,
    time::{Duration, Instant},
};

use base64::{
    Engine,
    engine::general_purpose::{STANDARD, STANDARD_NO_PAD},
};
use gsm_node_api::{
    Connection, DESCRIPTOR_SET, PLUGIN_MANAGEMENT_METHODS, R1_METHODS, TASK_METHODS,
};
use prost::Message;
use prost_reflect::{DescriptorPool, DynamicMessage, MessageDescriptor, MethodDescriptor};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tonic::{
    Code, Request, Status,
    client::Grpc,
    codec::{Codec, DecodeBuf, Decoder, EncodeBuf, Encoder},
    metadata::{Ascii, Binary, MetadataKey, MetadataValue},
};

pub const INFO: &str = "/gsm.agent.v1.NodeService/GetNodeInfo";
pub const CAPABILITIES: &str = "/gsm.agent.v1.NodeService/ListCapabilities";
pub const INVOKE: &str = "/gsm.agent.v1.PluginService/Invoke";
pub const CREATE_TRANSFER: &str = "/gsm.agent.v1.FileTransferService/CreateTransfer";
pub const RESOURCE_WATCH: &str = "/gsm.agent.v1.ResourceService/Watch";
pub const BEGIN_PACKAGE_UPLOAD: &str = "/gsm.agent.v1.PackageService/BeginUpload";
pub const GET_PLUGIN_CONFIG: &str = "/gsm.agent.v1.PluginManagementService/GetPluginConfig";
pub const SAVE_PLUGIN_CONFIG: &str = "/gsm.agent.v1.PluginManagementService/SavePluginConfig";
pub const CONFIG_BYTES: usize = 256 * 1024;
const PACKAGE_SERVICE: &str = "gsm.agent.v1.PackageService";
const PACKAGE_METHODS: [&str; 5] = ["GetPolicy", "BeginUpload", "GetUpload", "Prepare", "Apply"];
const FILE_TRANSFER_METHODS: [(&str, &str); 2] = [
    ("gsm.agent.v1.FileTransferService", "CreateTransfer"),
    ("gsm.agent.v1.FileTransferService", "GetTransferStatus"),
];
const OFFLINE_SUBMIT: &str = "file.offline.submit";
const OFFLINE_TASK: &str = "file.offline.download";

#[derive(Clone)]
pub struct Methods {
    methods: BTreeMap<String, MethodDescriptor>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Method {
    service: String,
    name: String,
    path: String,
    input: String,
    output: String,
    implemented: bool,
    server_streaming: bool,
}

impl Methods {
    pub fn new() -> Result<Self, String> {
        let pool =
            DescriptorPool::decode(DESCRIPTOR_SET).map_err(|_| "无法解码随包 Protobuf 描述符")?;
        let methods = pool
            .services()
            .flat_map(|service| service.methods().collect::<Vec<_>>())
            .map(|method| {
                (
                    format!("/{}/{}", method.parent_service().full_name(), method.name()),
                    method,
                )
            })
            .collect::<BTreeMap<_, _>>();
        for path in [INFO, CAPABILITIES, INVOKE] {
            if !methods.get(path).is_some_and(implemented) {
                return Err("随包描述符缺少 R1 一元方法".to_owned());
            }
        }
        Ok(Self { methods })
    }

    pub fn list(&self) -> Vec<Method> {
        self.methods
            .iter()
            .map(|(path, method)| Method {
                path: path.clone(),
                service: method.parent_service().full_name().to_owned(),
                name: method.name().to_owned(),
                input: method.input().full_name().to_owned(),
                output: method.output().full_name().to_owned(),
                implemented: implemented(method) || resource_watch(method),
                server_streaming: method.is_server_streaming(),
            })
            .collect()
    }

    pub fn prepare(&self, frame: Frame) -> Result<Prepared, Box<Reply>> {
        self.prepare_for(frame, implemented)
    }

    pub fn prepare_stream(&self, frame: Frame) -> Result<Prepared, Box<Reply>> {
        if frame.method != RESOURCE_WATCH {
            return Err(Reply::local("此入口只接受资源订阅方法").into());
        }
        self.prepare_for(frame, resource_watch)
    }

    fn prepare_for(
        &self,
        frame: Frame,
        supports: impl Fn(&MethodDescriptor) -> bool,
    ) -> Result<Prepared, Box<Reply>> {
        let method = self
            .methods
            .get(&frame.method)
            .filter(|m| supports(m))
            .ok_or_else(|| Reply::local("当前客户端不支持发送该方法"))?;
        let path = frame
            .method
            .parse()
            .map_err(|_| Reply::local("描述符的方法路径无效"))?;
        let mut json = serde_json::Deserializer::from_str(&frame.message);
        // 解析诊断可能引用用户刚填写的签名 URL；仅保留位置。
        let encoding_error = |error: serde_json::Error| {
            Reply::local(format!(
                "Protobuf JSON 无法编码：请检查第 {} 行、第 {} 列附近的字段和类型",
                error.line(),
                error.column()
            ))
        };
        let message =
            DynamicMessage::deserialize(method.input(), &mut json).map_err(encoding_error)?;
        json.end().map_err(encoding_error)?;
        if frame.method == SAVE_PLUGIN_CONFIG
            && message
                .get_field_by_name("json_text")
                .as_deref()
                .and_then(prost_reflect::Value::as_str)
                .is_some_and(|text| text.len() > CONFIG_BYTES)
        {
            return Err(Reply::local("配置超过 256 KiB；未发送").into());
        }
        let secret_input = if frame.method == INVOKE {
            serde_json::from_str::<Value>(&frame.message)
                .ok()
                .and_then(|body| {
                    (body["pluginId"].as_str().or(body["plugin_id"].as_str())
                        == Some("file.manager")
                        && body["action"].as_str() == Some(OFFLINE_SUBMIT))
                    .then(|| body["input"]["url"].as_str().unwrap_or_default().to_owned())
                })
        } else {
            None
        };
        let mutates = method.input().get_field_by_name("request_id").is_some()
            || (method.parent_service().full_name() == "gsm.agent.v1.TaskService"
                && method.name() == "CancelTask");
        let request_id = message
            .get_field_by_name("request_id")
            .as_deref()
            .and_then(prost_reflect::Value::as_str)
            .filter(|id| !id.is_empty())
            .map(str::to_owned);
        let mut request = Request::new(message);
        let deadline = Duration::from_millis(frame.deadline_ms);
        if frame.deadline_ms > 300_000 || (frame.deadline_ms == 0 && !resource_watch(method)) {
            let range = if resource_watch(method) {
                "0–300000"
            } else {
                "1–300000"
            };
            return Err(Reply::local(format!("deadline 须在 {range} 毫秒内")).into());
        }
        let metadata: BTreeMap<String, MetadataInput> = serde_json::from_str(&frame.metadata)
            .map_err(|_| Reply::local("metadata 须为 JSON 对象，值须为字符串或字符串数组"))?;
        for (key, values) in metadata {
            if reserved_metadata(&key) {
                return Err(Reply::local("不允许覆盖连接认证或 gRPC 协议 metadata").into());
            }
            let values = match values {
                MetadataInput::One(value) => vec![value],
                MetadataInput::Many(values) => values,
            };
            for value in values {
                if key.ends_with("-bin") {
                    let key: MetadataKey<Binary> = key
                        .parse()
                        .map_err(|_| Reply::local("二进制 metadata 键无效"))?;
                    let bytes = STANDARD
                        .decode(&value)
                        .or_else(|_| STANDARD_NO_PAD.decode(&value))
                        .map_err(|_| Reply::local("二进制 metadata 值须为 Base64"))?;
                    request
                        .metadata_mut()
                        .append_bin(key, MetadataValue::from_bytes(&bytes));
                } else {
                    let key: MetadataKey<Ascii> =
                        key.parse().map_err(|_| Reply::local("metadata 键无效"))?;
                    let value = value
                        .parse()
                        .map_err(|_| Reply::local("文本 metadata 值须为可打印 ASCII"))?;
                    request.metadata_mut().append(key, value);
                }
            }
        }
        Ok(Prepared {
            request,
            request_id,
            path,
            output: method.output(),
            deadline,
            mutates,
            secret_input,
        })
    }

    pub fn read_only(&self, method: &str) -> Result<Prepared, Box<Reply>> {
        self.prepare(Frame {
            method: method.to_owned(),
            message: "{}".to_owned(),
            metadata: "{}".to_owned(),
            deadline_ms: 3500,
        })
    }
}

fn implemented(method: &MethodDescriptor) -> bool {
    let key = (method.parent_service().full_name(), method.name());
    !method.is_client_streaming()
        && !method.is_server_streaming()
        && (R1_METHODS.contains(&key)
            || PLUGIN_MANAGEMENT_METHODS.contains(&key)
            || TASK_METHODS.contains(&key)
            || FILE_TRANSFER_METHODS.contains(&key)
            || (key.0 == PACKAGE_SERVICE && PACKAGE_METHODS.contains(&key.1)))
}

fn resource_watch(method: &MethodDescriptor) -> bool {
    method.parent_service().full_name() == "gsm.agent.v1.ResourceService"
        && method.name() == "Watch"
        && !method.is_client_streaming()
        && method.is_server_streaming()
}

fn reserved_metadata(key: &str) -> bool {
    let key = key.to_ascii_lowercase();
    key.starts_with("grpc-")
        || matches!(
            key.as_str(),
            "authorization"
                | "proxy-authorization"
                | "cookie"
                | "set-cookie"
                | "host"
                | "content-type"
                | "content-length"
                | "connection"
                | "transfer-encoding"
                | "te"
                | "user-agent"
        )
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Frame {
    pub method: String,
    pub message: String,
    pub metadata: String,
    pub deadline_ms: u64,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum MetadataInput {
    One(String),
    Many(Vec<String>),
}

pub struct Prepared {
    request: Request<DynamicMessage>,
    request_id: Option<String>,
    path: tonic::codegen::http::uri::PathAndQuery,
    output: MessageDescriptor,
    deadline: Duration,
    mutates: bool,
    secret_input: Option<String>,
}

impl Prepared {
    pub fn stream_run(&self) -> Option<Value> {
        serde_json::to_value(self.request.get_ref())
            .ok()?
            .get("run")
            .cloned()
    }

    pub async fn start_stream(
        self,
        connection: &Connection,
    ) -> Result<
        (
            tonic::Streaming<DynamicMessage>,
            Option<tokio::time::Instant>,
        ),
        Reply,
    > {
        let started = tokio::time::Instant::now();
        let deadline = (!self.deadline.is_zero()).then(|| started + self.deadline);
        let open_by = deadline.unwrap_or(started + Duration::from_secs(10));
        let mut grpc = Grpc::new(connection.channel());
        if !matches!(
            tokio::time::timeout_at(open_by, grpc.ready()).await,
            Ok(Ok(()))
        ) {
            return Err(Reply::local("gRPC 通道尚未就绪；未提交资源订阅"));
        }
        let mut request = self.request;
        if let Some(deadline) = deadline {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                return Err(Reply::local("发送前已超过 deadline"));
            }
            request.set_timeout(remaining);
        }
        connection.authorize(&mut request);
        match tokio::time::timeout_at(
            open_by,
            grpc.server_streaming(request, self.path, DynamicCodec(self.output)),
        )
        .await
        {
            Ok(Ok(response)) => Ok((response.into_inner(), deadline)),
            Ok(Err(status)) => Err(Reply::stream_status(&status)),
            Err(_) => Err(Reply::stream_timeout()),
        }
    }

    pub async fn send(self, connection: &Connection) -> Reply {
        let Self {
            mut request,
            request_id,
            path,
            output,
            deadline,
            mutates,
            secret_input,
        } = self;
        let file_transfer = path
            .path()
            .starts_with("/gsm.agent.v1.FileTransferService/");
        let package_rpc = path
            .path()
            .strip_prefix('/')
            .is_some_and(|path| path.starts_with(PACKAGE_SERVICE));
        let keep_ticket = file_transfer || path.path() == BEGIN_PACKAGE_UPLOAD;
        let started = Instant::now();
        let mut grpc = Grpc::new(connection.channel());
        let result = tokio::time::timeout(deadline, grpc.ready()).await;
        let mut reply = match result {
            Ok(Ok(())) => {
                let remaining = deadline.saturating_sub(started.elapsed());
                if remaining.is_zero() {
                    Reply::failure("not_sent", None, "发送前已超过 deadline", false)
                } else {
                    request.set_timeout(remaining);
                    connection.authorize(&mut request);
                    match tokio::time::timeout(
                        remaining,
                        grpc.unary(request, path, DynamicCodec(output)),
                    )
                    .await
                    {
                        Ok(Ok(response)) => match serde_json::to_value(response.into_inner()) {
                            Ok(response) => Reply {
                                phase: "rpc",
                                code: Some("OK"),
                                reason: None,
                                response: Some(response),
                                request_id: None,
                                elapsed_ms: 0,
                                outcome_unknown: false,
                            },
                            Err(_) => Reply::failure(
                                "response",
                                Some("OK"),
                                "已收到成功状态，但无法解码响应",
                                mutates,
                            ),
                        },
                        Ok(Err(status)) => {
                            let code = status.code();
                            let uncertain = mutates
                                && matches!(
                                    code,
                                    Code::Cancelled
                                        | Code::Aborted
                                        | Code::Unknown
                                        | Code::DeadlineExceeded
                                        | Code::Internal
                                        | Code::Unavailable
                                        | Code::DataLoss
                                );
                            Reply::failure(
                                "rpc",
                                Some(code_name(code)),
                                status.message(),
                                uncertain,
                            )
                        }
                        Err(_) => Reply::failure(
                            "deadline",
                            None,
                            "本地 deadline 已到，未收到 gRPC 回执",
                            mutates,
                        ),
                    }
                }
            }
            _ => Reply::failure("not_sent", None, "gRPC 通道尚未就绪；未提交本次请求", false),
        };
        reply.request_id = request_id;
        reply.redact_file_details(
            secret_input.as_deref(),
            file_transfer || package_rpc,
            keep_ticket,
        );
        reply.elapsed_ms = started.elapsed().as_millis().try_into().unwrap_or(u64::MAX);
        reply
    }
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Reply {
    pub phase: &'static str,
    pub code: Option<&'static str>,
    pub reason: Option<String>,
    pub response: Option<Value>,
    pub request_id: Option<String>,
    pub elapsed_ms: u64,
    pub outcome_unknown: bool,
}

impl Reply {
    pub fn stream_status(status: &Status) -> Self {
        Self::failure(
            "rpc",
            Some(code_name(status.code())),
            status.message(),
            false,
        )
    }

    pub fn stream_timeout() -> Self {
        Self::failure(
            "deadline",
            Some("DEADLINE_EXCEEDED"),
            "资源订阅已达到 deadline",
            false,
        )
    }

    pub fn local(reason: impl Into<String>) -> Self {
        Self::failure("not_sent", None, reason, false)
    }

    pub fn failure(
        phase: &'static str,
        code: Option<&'static str>,
        reason: impl Into<String>,
        outcome_unknown: bool,
    ) -> Self {
        Self {
            phase,
            code,
            reason: Some(reason.into()),
            response: None,
            request_id: None,
            elapsed_ms: 0,
            outcome_unknown,
        }
    }

    pub fn redact(&mut self, token: &str) {
        self.redact_using(|text| redact_text(text, token));
    }

    fn redact_file_details(
        &mut self,
        secret_input: Option<&str>,
        transfer: bool,
        keep_ticket: bool,
    ) {
        let offline_task = self.response.as_ref().is_some_and(|value| {
            (value["pluginId"] == "file.manager" && value["action"] == OFFLINE_TASK)
                || (value["task"]["pluginId"] == "file.manager"
                    && value["task"]["action"] == OFFLINE_TASK)
        });
        if let Some(secret) = secret_input {
            self.redact(secret);
        }
        let package_task = self.response.as_ref().is_some_and(|value| {
            value["pluginId"] == "@package-maintenance"
                && matches!(
                    value["action"].as_str(),
                    Some("package.prepare" | "package.apply")
                )
        });
        if secret_input.is_some() || offline_task || package_task || transfer {
            if let Some(reason) = &mut self.reason {
                hide_url_diagnostic(reason);
            }
            if let Some(response) = &mut self.response {
                redact_file_value(response, keep_ticket);
            }
        }
    }

    pub fn redact_ascii_case(&mut self, secret: &str) {
        let secret = secret.to_ascii_lowercase();
        self.redact_using(|text| {
            let folded = text.to_ascii_lowercase();
            let mut matches = folded.match_indices(&secret);
            let Some(first) = matches.next() else {
                return Cow::Borrowed(text);
            };
            let mut clean = String::new();
            let mut start = 0;
            for (index, _) in std::iter::once(first).chain(matches) {
                clean.push_str(&text[start..index]);
                clean.push_str("[已隐藏]");
                start = index + secret.len();
            }
            clean.push_str(&text[start..]);
            Cow::Owned(clean)
        });
    }

    fn redact_using(&mut self, redact: impl for<'a> Fn(&'a str) -> Cow<'a, str>) {
        if let Some(reason) = &mut self.reason {
            *reason = redact(reason).into_owned();
        }
        if let Some(id) = &mut self.request_id {
            *id = redact(id).into_owned();
        }
        if let Some(response) = &mut self.response {
            redact_value(response, &redact);
        }
    }
}

fn hide_url_diagnostic(text: &mut String) {
    if text.contains("://") || text.contains(":\\/\\/") || text.contains("/gsm/package-upload/") {
        *text = "诊断含非公开 URL，已隐藏；请依据状态码与任务状态排查".into();
    }
}

fn redact_file_value(value: &mut Value, keep_ticket: bool) {
    match value {
        Value::String(text) => hide_url_diagnostic(text),
        Value::Array(values) => values
            .iter_mut()
            .for_each(|value| redact_file_value(value, false)),
        Value::Object(values) => {
            values.retain(|key, _| {
                !matches!(
                    key.to_ascii_lowercase().replace('_', "").as_str(),
                    "url" | "httpsurl"
                ) || (keep_ticket && key == "httpsUrl")
            });
            for (key, value) in values {
                if !(keep_ticket && key == "httpsUrl") {
                    redact_file_value(value, false);
                }
            }
        }
        _ => {}
    }
}

fn code_name(code: Code) -> &'static str {
    match code {
        Code::Ok => "OK",
        Code::Cancelled => "CANCELLED",
        Code::Unknown => "UNKNOWN",
        Code::InvalidArgument => "INVALID_ARGUMENT",
        Code::DeadlineExceeded => "DEADLINE_EXCEEDED",
        Code::NotFound => "NOT_FOUND",
        Code::AlreadyExists => "ALREADY_EXISTS",
        Code::PermissionDenied => "PERMISSION_DENIED",
        Code::ResourceExhausted => "RESOURCE_EXHAUSTED",
        Code::FailedPrecondition => "FAILED_PRECONDITION",
        Code::Aborted => "ABORTED",
        Code::OutOfRange => "OUT_OF_RANGE",
        Code::Unimplemented => "UNIMPLEMENTED",
        Code::Internal => "INTERNAL",
        Code::Unavailable => "UNAVAILABLE",
        Code::DataLoss => "DATA_LOSS",
        Code::Unauthenticated => "UNAUTHENTICATED",
    }
}

fn redact_text<'a>(text: &'a str, token: &str) -> Cow<'a, str> {
    if !token.is_empty() && text.contains(token) {
        text.replace(token, "[已隐藏]").into()
    } else {
        text.into()
    }
}

fn redact_value(value: &mut Value, redact: &impl for<'a> Fn(&'a str) -> Cow<'a, str>) {
    match value {
        Value::String(text) => *text = redact(text).into_owned(),
        Value::Array(values) => values
            .iter_mut()
            .for_each(|value| redact_value(value, redact)),
        Value::Object(values) => {
            *values = std::mem::take(values)
                .into_iter()
                .map(|(key, mut value)| {
                    let sensitive = matches!(
                        key.to_ascii_lowercase().replace(['-', '_'], "").as_str(),
                        "authorization"
                            | "proxyauthorization"
                            | "token"
                            | "nodetoken"
                            | "accesstoken"
                            | "refreshtoken"
                            | "privatekey"
                            | "password"
                            | "cookie"
                            | "setcookie"
                    );
                    if sensitive {
                        value = json!("[已隐藏]");
                    } else {
                        redact_value(&mut value, redact);
                    }
                    (redact(&key).into_owned(), value)
                })
                .collect();
        }
        _ => {}
    }
}

struct DynamicCodec(MessageDescriptor);
struct DynamicEncoder;
struct DynamicDecoder(MessageDescriptor);

impl Codec for DynamicCodec {
    type Encode = DynamicMessage;
    type Decode = DynamicMessage;
    type Encoder = DynamicEncoder;
    type Decoder = DynamicDecoder;
    fn encoder(&mut self) -> Self::Encoder {
        DynamicEncoder
    }
    fn decoder(&mut self) -> Self::Decoder {
        DynamicDecoder(self.0.clone())
    }
}

impl Encoder for DynamicEncoder {
    type Item = DynamicMessage;
    type Error = Status;
    fn encode(&mut self, value: DynamicMessage, buf: &mut EncodeBuf<'_>) -> Result<(), Status> {
        value
            .encode(buf)
            .map_err(|_| Status::internal("请求编码失败"))
    }
}

impl Decoder for DynamicDecoder {
    type Item = DynamicMessage;
    type Error = Status;
    fn decode(&mut self, buf: &mut DecodeBuf<'_>) -> Result<Option<DynamicMessage>, Status> {
        DynamicMessage::decode(self.0.clone(), buf)
            .map(Some)
            .map_err(|_| Status::internal("响应解码失败"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(message: &str, metadata: &str) -> Frame {
        Frame {
            method: INVOKE.to_owned(),
            message: message.to_owned(),
            metadata: metadata.to_owned(),
            deadline_ms: 4000,
        }
    }

    #[test]
    fn descriptor_and_strict_json() {
        let methods = Methods::new().unwrap();
        assert_eq!(
            methods.list().iter().filter(|m| m.implemented).count(),
            R1_METHODS.len()
                + PLUGIN_MANAGEMENT_METHODS.len()
                + TASK_METHODS.len()
                + FILE_TRANSFER_METHODS.len()
                + PACKAGE_METHODS.len()
                + 1
        );
        let list = methods
            .read_only("/gsm.agent.v1.PluginManagementService/ListPlugins")
            .unwrap_or_else(|_| panic!("valid inventory request rejected"));
        assert!(!list.mutates);
        let mut enable = frame(
            r#"{"requestId":"manage-1","pluginId":"example","enabled":false}"#,
            "{}",
        );
        enable.method = "/gsm.agent.v1.PluginManagementService/SetPluginEnabled".into();
        let enable = methods
            .prepare(enable)
            .unwrap_or_else(|_| panic!("valid management request rejected"));
        assert!(enable.mutates);
        assert_eq!(enable.request_id.as_deref(), Some("manage-1"));
        assert!(methods.list().iter().any(|m| !m.implemented));
        let valid = methods.prepare(frame(r#"{"requestId":"r-17","pluginId":"unused","action":"echo","input":{"text":"C:\\path with spaces\""}}"#, r#"{"x-test":["alpha","beta"],"x-test-bin":"AQI="}"#));
        assert_eq!(
            valid
                .unwrap_or_else(|_| panic!("valid request rejected"))
                .request_id
                .as_deref(),
            Some("r-17")
        );
        assert!(
            methods
                .prepare(frame(r#"{"requestId":123}"#, "{}"))
                .is_err()
        );
        assert!(
            methods
                .prepare(frame(r#"{"notFound":true}"#, "{}"))
                .is_err()
        );
        assert!(methods.prepare(frame("{} {}", "{}")).is_err());
        assert!(
            methods
                .prepare(frame("{}", r#"{"Authorization":"Bearer user"}"#))
                .is_err()
        );
        assert!(
            methods
                .prepare(frame("{}", r#"{"grpc-timeout":"10S"}"#))
                .is_err()
        );
        assert!(
            methods
                .prepare(frame("{}", r#"{"x-test-bin":"invalid%"}"#))
                .is_err()
        );
    }

    #[test]
    fn reload_uses_the_mutating_management_contract() {
        let methods = Methods::new().unwrap();
        let prepare = |message| {
            let mut reload = frame(message, "{}");
            reload.method = "/gsm.agent.v1.PluginManagementService/ReloadPlugin".into();
            methods.prepare(reload)
        };
        let reload = prepare(r#"{"requestId":"reload-1","pluginId":"example"}"#)
            .unwrap_or_else(|_| panic!("valid reload request rejected"));
        assert!(reload.mutates);
        assert_eq!(reload.request_id.as_deref(), Some("reload-1"));
        assert_eq!(
            reload.output.full_name(),
            "gsm.agent.v1.PluginMutationReply"
        );
        assert!(
            prepare(r#"{"requestId":"reload-1","pluginId":"example","configPath":"hidden.json"}"#)
                .is_err()
        );
    }

    #[test]
    fn task_methods_accept_lookup_and_distinguish_cancel() {
        let methods = Methods::new().unwrap();
        for message in [
            r#"{"taskId":"task-1"}"#,
            r#"{"submissionKey":{"pluginId":"probe.echo","action":"echo","requestId":"request-1"}}"#,
        ] {
            let mut get = frame(message, "{}");
            get.method = "/gsm.agent.v1.TaskService/GetTask".into();
            let get = methods
                .prepare(get)
                .unwrap_or_else(|_| panic!("valid task query rejected"));
            assert!(!get.mutates);
            assert_eq!(get.output.full_name(), "gsm.agent.v1.TaskStatus");
        }
        let mut cancel = frame(r#"{"taskId":"task-1"}"#, "{}");
        cancel.method = "/gsm.agent.v1.TaskService/CancelTask".into();
        let cancel = methods
            .prepare(cancel)
            .unwrap_or_else(|_| panic!("valid task cancellation rejected"));
        assert!(cancel.mutates);
        assert_eq!(cancel.output.full_name(), "gsm.agent.v1.TaskStatus");
    }

    #[test]
    fn file_transfer_and_offline_privacy() {
        let methods = Methods::new().unwrap();
        let mut transfer = frame(
            r#"{"requestId":"r-1","direction":"TRANSFER_DIRECTION_DOWNLOAD","path":"/file","maxBytesPerSecond":"18446744073709551615"}"#,
            "{}",
        );
        transfer.method = CREATE_TRANSFER.to_owned();
        let transfer = methods
            .prepare(transfer)
            .unwrap_or_else(|_| panic!("valid transfer rejected"));
        assert!(transfer.mutates);
        assert_eq!(
            transfer
                .request
                .get_ref()
                .get_field_by_name("max_bytes_per_second")
                .as_deref(),
            Some(&prost_reflect::Value::U64(u64::MAX))
        );
        let source = "https://source.invalid/file?signature=secret";
        let offline = methods.prepare(frame(&json!({"requestId":"r-2","pluginId":"file.manager","action":OFFLINE_SUBMIT,"input":{"url":source,"path":"/file"}}).to_string(), "{}"))
            .unwrap_or_else(|_| panic!("valid offline download rejected"));
        assert_eq!(offline.secret_input.as_deref(), Some(source));
        let mut result = Reply::local(format!("failed {source}"));
        result.response = Some(
            json!({"task":{"pluginId":"file.manager","action":OFFLINE_TASK,"output":{"url":source,"error":"https://redirect.invalid/private","path":"/file"}}}),
        );
        result.redact_file_details(Some(source), false, false);
        let display = serde_json::to_string(&result).unwrap();
        assert!(!display.contains("secret"));
        assert!(!display.contains("redirect.invalid"));
        assert!(display.contains("/file"));
        let mut ticket = Reply::local("unreachable https://agent.invalid/private");
        ticket.response =
            Some(json!({"httpsUrl":"https://agent.invalid/ticket","transferId":"id"}));
        ticket.redact_file_details(None, true, true);
        assert_eq!(
            ticket.response.unwrap()["httpsUrl"],
            "https://agent.invalid/ticket"
        );
        assert!(!ticket.reason.unwrap().contains("agent.invalid"));
    }

    #[test]
    fn package_task_diagnostics_do_not_expose_relative_tickets() {
        let mut reply = Reply::local("failed /gsm/package-upload/id/one-time-private");
        reply.response = Some(
            json!({"pluginId":"@package-maintenance", "action":"package.apply", "error":"transfer /gsm/package-upload/id/one-time-private", "taskId":"original"}),
        );
        reply.redact_file_details(None, false, false);
        let display = serde_json::to_string(&reply).unwrap();
        assert!(!display.contains("one-time-private"));
        assert!(display.contains("original"));
    }

    #[test]
    fn redacts_active_credential_and_named_secret_but_preserves_other_text() {
        let mut value = json!({"output":{"text":"prefix synthetic-value","path":"D:\\other path", "authorization":"different-secret"},"synthetic-value": 42});
        redact_value(&mut value, &|text| redact_text(text, "synthetic-value"));
        assert_eq!(value["output"]["text"], "prefix [已隐藏]");
        assert_eq!(value["output"]["path"], "D:\\other path");
        assert_eq!(value["output"]["authorization"], "[已隐藏]");
        assert_eq!(value["[已隐藏]"], 42);
    }
}
