use crate::Config;
use gsm_network_probe::{
    CHUNK_SIZE, CONTENT, DATA_SIZE, RECEIPT_HEADER, SSE_EVENTS, fill_data, fixture_digest,
};
use gsm_network_sdk::{DownloadOptions, Field, NetworkClient, RequestOptions, UploadOptions};
use gsm_plugin_sdk::{Action, Call, CallCode, CallError, Object, TaskContext, TaskProgress};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{num::NonZeroU64, sync::Arc, time::Instant};
use tempfile::TempDir;
use tokio::io::AsyncWriteExt;

const REQUEST: &str = "probe.request";
pub const DOWNLOAD: &str = "probe.download";
pub const UPLOAD: &str = "probe.upload";
const MAX_RATE: u64 = 16 * 1024 * 1024;
const MIN_RATE: u64 = 16 * 1024;

pub(crate) fn catalog() -> Vec<Action> {
    [
        (REQUEST, &["ok", "reject", "sse"][..]),
        (
            DOWNLOAD,
            &["known", "unknown", "truncated", "badDigest"][..],
        ),
        (UPLOAD, &["ok", "reject", "lostReceipt"][..]),
    ]
    .into_iter()
    .map(|(name, scenarios)| {
        let mut properties = json!({
            "scenario": {"type": "string", "enum": scenarios, "default": scenarios[0]},
        });
        if name != REQUEST {
            properties["maxBytesPerSecond"] =
                json!({"type": "integer", "minimum": MIN_RATE, "maximum": MAX_RATE});
        }
        Action {
            name: name.into(),
            input_schema: object(json!({
                "type": "object", "additionalProperties": false, "properties": properties,
            })),
            output_schema: object(json!({"type": "object"})),
        }
    })
    .collect()
}

pub(crate) async fn dispatch(
    call: Call,
    context: TaskContext,
    config: Arc<Config>,
) -> Result<Object, CallError> {
    let client = NetworkClient::new(&context);
    let start = Instant::now();
    match call.action.as_str() {
        REQUEST => request(&client, &config, &call.input).await,
        DOWNLOAD => download(&client, &config, &call.input, start).await,
        UPLOAD => upload(&client, &config, &call.input, start).await,
        _ => Err(CallError::unknown_action()),
    }
}

async fn request(
    client: &NetworkClient,
    config: &Config,
    input: &Object,
) -> Result<Object, CallError> {
    let (name, _) = parse_input(input, "ok", false)?;
    let (endpoint, expected_status, expected_body) = match name {
        "ok" => ("status", 200, CONTENT.to_vec()),
        "reject" => ("reject", 422, Vec::new()),
        "sse" => ("sse", 200, SSE_EVENTS.concat()),
        _ => return Err(CallError::invalid("未知的短请求测试场景")),
    };
    let mut options = request_options(config, endpoint);
    if name == "sse" {
        options
            .headers
            .push(Field::new("Accept", "text/event-stream"));
    }
    let result = client.request(options, "GET", None).await?;
    if result.head.status != expected_status || result.body != expected_body {
        return Err(internal("短请求状态或内容与测试夹具不匹配"));
    }
    Ok(object(json!({
        "scenario": name,
        "status": result.head.status,
        "protocol": result.head.protocol,
        "bytes": result.body.len(),
        "sha256": hex::encode(Sha256::digest(&result.body)),
        "sseEvents": if name == "sse" { SSE_EVENTS.len() } else { 0 },
    })))
}

async fn download(
    client: &NetworkClient,
    config: &Config,
    input: &Object,
    start: Instant,
) -> Result<Object, CallError> {
    let (name, rate) = parse_input(input, "known", true)?;
    let endpoint = match name {
        "known" | "badDigest" => "download",
        "unknown" => "download-unknown",
        "truncated" => "download-truncated",
        _ => return Err(CallError::invalid("未知的下载测试场景")),
    };
    let temp = dataset(config)?;
    let mut options = DownloadOptions::new(
        request_options(config, endpoint),
        temp.path().join("download.bin"),
    );
    let destination = options.destination.clone();
    let digest = fixture_digest();
    options.sha256 = Some(if name == "badDigest" { [0; 32] } else { digest });
    options.max_bytes_per_second = rate;
    let mut progress = Progress::default();
    let result = match client
        .download(options, |update| progress.record(update))
        .await
    {
        Err(error) => {
            if destination.exists() {
                return Err(internal("失败下载错误发布了目标文件"));
            }
            return Err(error.into());
        }
        Ok(result) => result,
    };
    let digest = hex::encode(digest);
    if matches!(name, "badDigest" | "truncated") {
        return Err(internal("故障下载不应成功"));
    }
    if result.response.status != 200
        || result.bytes_transferred != DATA_SIZE as u64
        || result.sha256.as_deref() != Some(digest.as_str())
        || result.response.content_length != (name == "known").then_some(DATA_SIZE as u64)
    {
        return Err(internal("下载回执中的状态、字节数、长度或摘要与预期不符"));
    }
    let committed = tokio::fs::read(&destination)
        .await
        .map_err(|_| internal("无法回读已提交下载文件"))?;
    if hex::encode(Sha256::digest(&committed)) != digest {
        return Err(internal("已提交下载文件摘要与预期不符"));
    }
    Ok(summary(
        name,
        result.response.status,
        &digest,
        &progress,
        start,
    ))
}

async fn upload(
    client: &NetworkClient,
    config: &Config,
    input: &Object,
    start: Instant,
) -> Result<Object, CallError> {
    let (name, rate) = parse_input(input, "ok", true)?;
    let endpoint = match name {
        "ok" => "upload",
        "reject" => "upload-reject",
        "lostReceipt" => "upload-lost-receipt",
        _ => return Err(CallError::invalid("未知的上传测试场景")),
    };
    let temp = dataset(config)?;
    let source = temp.path().join("upload.bin");
    let mut file = tokio::fs::File::create(&source)
        .await
        .map_err(|_| internal("无法创建测试源文件"))?;
    let mut bytes = [0; CHUNK_SIZE];
    for offset in (0..DATA_SIZE).step_by(CHUNK_SIZE) {
        let count = (DATA_SIZE - offset).min(bytes.len());
        fill_data(offset, &mut bytes[..count]);
        file.write_all(&bytes[..count])
            .await
            .map_err(|_| internal("无法写入测试源文件"))?;
    }
    file.flush()
        .await
        .map_err(|_| internal("无法刷新测试源文件"))?;
    drop(file);
    let digest = hex::encode(fixture_digest());
    let mut options = UploadOptions::new(request_options(config, endpoint), source);
    options.max_bytes_per_second = rate;
    let mut progress = Progress::default();
    let result = client
        .upload(options, |update| progress.record(update))
        .await?;
    let receipt = result
        .response
        .headers
        .iter()
        .find(|field| field.name.eq_ignore_ascii_case(RECEIPT_HEADER));
    if name != "ok"
        || result.response.status != 201
        || result.bytes_transferred != DATA_SIZE as u64
        || receipt.is_none_or(|field| field.value != digest)
    {
        return Err(CallError {
            code: CallCode::OutcomeUnknown,
            message: "缺少与上传源匹配的远端摘要回执；不自动重试".into(),
        });
    }
    Ok(summary(
        name,
        result.response.status,
        &digest,
        &progress,
        start,
    ))
}

fn request_options(config: &Config, endpoint: &'static str) -> RequestOptions {
    let mut options = RequestOptions::new(
        format!("http://{}/{endpoint}", config.fixture_address),
        "gsm-network-probe/0.1",
    );
    options.protocol = gsm_network_sdk::Protocol::Http1;
    options
}

fn dataset(config: &Config) -> Result<TempDir, CallError> {
    let directory = config
        .dataset_directory
        .as_ref()
        .ok_or_else(|| CallError::invalid("请在探针本机配置中指定测试数据目录"))?;
    tempfile::Builder::new()
        .prefix("gsm-network-probe-")
        .tempdir_in(directory)
        .map_err(|_| internal("无法在配置的目录创建独占测试子目录"))
}

fn parse_input<'a>(
    input: &'a Object,
    default: &'static str,
    allow_rate: bool,
) -> Result<(&'a str, Option<NonZeroU64>), CallError> {
    if input
        .keys()
        .any(|key| key != "scenario" && !(allow_rate && key == "maxBytesPerSecond"))
    {
        return Err(CallError::invalid("存在未声明的探针参数"));
    }
    let scenario = match input.get("scenario") {
        Some(Value::String(value)) => value,
        Some(_) => return Err(CallError::invalid("scenario 必须是固定枚举字符串")),
        None => default,
    };
    // Protobuf Struct 中数值会经过 f64；先验证整数和范围，再转换。
    let rate = match input.get("maxBytesPerSecond") {
        Some(value) => {
            let n = value
                .as_f64()
                .filter(|n| n.fract() == 0.0 && (MIN_RATE as f64..=MAX_RATE as f64).contains(n))
                .ok_or_else(|| CallError::invalid("限速必须是 16384 至 16777216 之间的整数"))?;
            NonZeroU64::new(n as u64)
        }
        None => None,
    };
    Ok((scenario, rate))
}

#[derive(Default)]
struct Progress {
    count: usize,
    bytes: u64,
    total: Option<u64>,
    regressed: bool,
}

impl Progress {
    fn record(&mut self, update: &TaskProgress) {
        self.count += 1;
        self.regressed |= update.bytes_transferred < self.bytes;
        self.bytes = update.bytes_transferred;
        self.total = update.total_bytes;
    }
}

fn summary(name: &str, status: u16, digest: &str, stats: &Progress, start: Instant) -> Object {
    object(json!({
        "scenario": name,
        "status": status,
        "bytes": DATA_SIZE,
        "sha256": digest,
        "elapsedMs": start.elapsed().as_millis() as u64,
        "progressSamples": stats.count,
        "progressBytes": stats.bytes,
        "progressTotal": stats.total,
        "progressRegressed": stats.regressed,
    }))
}

fn object(value: Value) -> Object {
    match value {
        Value::Object(fields) => fields,
        _ => unreachable!("固定 JSON 必须是对象"),
    }
}

fn internal(message: &'static str) -> CallError {
    CallError {
        code: CallCode::Internal,
        message: message.into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numeric_input_matches_protobuf_struct_and_is_bounded() {
        let accepted = object(json!({"maxBytesPerSecond":131072.0}));
        let (_, rate) = parse_input(&accepted, "known", true).ok().unwrap();
        assert_eq!(rate.unwrap().get(), 131072);
        for bad in [
            json!(0),
            json!(16384.5),
            json!("131072"),
            json!(16777217),
            json!(true),
        ] {
            assert!(parse_input(&object(json!({"maxBytesPerSecond":bad})), "known", true).is_err());
        }
    }

    #[test]
    fn public_input_never_accepts_a_destination_or_raw_path() {
        for key in ["url", "path", "target", "headers", "method", "destination"] {
            assert!(
                parse_input(
                    &Object::from_iter([(key.to_string(), json!("x"))]),
                    "ok",
                    true
                )
                .is_err()
            );
        }
        let rate = object(json!({"maxBytesPerSecond":131072}));
        assert!(parse_input(&rate, "ok", false).is_err());
    }
}
