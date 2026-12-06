use crate::model::{BUFFERED_BYTES, CHUNK_BYTES, SHORT_TIMEOUT_MS, decode, head, kind, params};
use crate::{Field, NetworkClient, NetworkError, RequestOptions, Response, ResponseHead};
use gsm_plugin_sdk::{BridgeMessage, BridgeReceiver, BridgeSender};
use serde::Deserialize;
use serde_json::{Value, json};

pub struct HttpRequestBody(BridgeSender);

impl HttpRequestBody {
    pub async fn write(&mut self, bytes: &[u8]) -> Result<(), NetworkError> {
        for chunk in bytes.chunks(CHUNK_BYTES) {
            self.0.send_data(chunk.to_vec()).await?;
        }
        Ok(())
    }

    /// 结束写入方向，不取消对端响应。
    pub async fn finish(&mut self) -> Result<(), NetworkError> {
        self.0.send_eof().await.map_err(Into::into)
    }
}

pub struct HttpResponseReader(BridgeReceiver);

impl HttpResponseReader {
    /// 取得响应；调用方可并行发送请求正文，避免全双工流程互相等待。
    pub async fn response(mut self) -> Result<HttpBody, NetworkError> {
        let head = head(self.0.recv().await?)?;
        Ok(HttpBody {
            head,
            receiver: self.0,
            trailers: vec![],
            trailers_seen: false,
            eof: false,
            done: false,
        })
    }
}

pub struct HttpBody {
    pub head: ResponseHead,
    receiver: BridgeReceiver,
    trailers: Vec<Field>,
    trailers_seen: bool,
    eof: bool,
    done: bool,
}

#[derive(Deserialize)]
struct Trailers {
    headers: Vec<Field>,
}

impl HttpBody {
    /// None 表示已收到确定终态，不仅是读到正文 EOF。
    pub async fn next_chunk(&mut self) -> Result<Option<Vec<u8>>, NetworkError> {
        if self.done {
            return Ok(None);
        }
        loop {
            match self.receiver.recv().await? {
                Some(BridgeMessage::Data(data)) if !self.eof && !self.trailers_seen => {
                    return Ok(Some(data));
                }
                Some(BridgeMessage::Event(event))
                    if !self.eof && !self.trailers_seen && kind(&event) == Some("trailers") =>
                {
                    self.trailers = decode::<Trailers>(event, "响应尾部字段无效")?.headers;
                    self.trailers_seen = true;
                }
                Some(BridgeMessage::Eof) if !self.eof => self.eof = true,
                None if self.eof => {
                    self.done = true;
                    return Ok(None);
                }
                _ => return Err(NetworkError::Protocol("响应帧顺序无效或缺少 EOF")),
            }
        }
    }

    pub fn trailers(&self) -> &[Field] {
        &self.trailers
    }

    async fn collect(mut self) -> Result<Response, NetworkError> {
        let mut bytes = Vec::new();
        while let Some(chunk) = self.next_chunk().await? {
            if chunk.len() > BUFFERED_BYTES.saturating_sub(bytes.len()) {
                return Err(NetworkError::Limit);
            }
            bytes.extend_from_slice(&chunk);
        }
        Ok(Response {
            head: self.head,
            body: bytes,
            trailers: self.trailers,
        })
    }
}

impl NetworkClient {
    /// 短请求。正文和响应各最多 1 MiB，总时限不超过 5 秒。
    pub async fn request(
        &self,
        mut options: RequestOptions,
        method: &str,
        body: Option<Vec<u8>>,
    ) -> Result<Response, NetworkError> {
        if body
            .as_ref()
            .is_some_and(|body| body.len() > BUFFERED_BYTES)
        {
            return Err(NetworkError::Limit);
        }
        if options
            .timeout_ms
            .is_some_and(|limit| limit.get() > SHORT_TIMEOUT_MS)
        {
            return Err(NetworkError::Invalid(
                "短请求超时不得超过 5 秒；长请求须走持久任务",
            ));
        }
        options.timeout_ms = options
            .timeout_ms
            .or(std::num::NonZeroU64::new(SHORT_TIMEOUT_MS));
        let size = body.as_ref().map(|body| body.len() as u64);
        let (mut sender, receiver) = self.http(options, method, size.is_some(), size).await?;
        let write = async {
            if let Some(body) = body {
                sender.write(&body).await?;
            }
            sender.finish().await
        };
        let receive = async { receiver.response().await?.collect().await };
        // 清理方向分开：先观察已到达的实际 HTTP 回执，不能被对端提前关写覆盖。
        let (sent, received) = tokio::join!(write, receive);
        let response = received?;
        if response.head.is_success() && body_required(size) && sent.is_err() {
            return Err(NetworkError::unknown("请求正文未确认送出，远端结果未知"));
        }
        Ok(response)
    }

    /// 完成写入时须调用 `HttpRequestBody::finish`（即使没有正文）；提前丢弃未完成的任一方向会取消流。
    pub async fn request_stream(
        &self,
        options: RequestOptions,
        method: &str,
        has_body: bool,
        content_length: Option<u64>,
    ) -> Result<(HttpRequestBody, HttpResponseReader), NetworkError> {
        self.require_task()?;
        self.http(options, method, has_body, content_length).await
    }

    /// 同一个 Worker 内普通长期订阅，而非等待副作用完成的业务任务。
    pub async fn subscribe_sse(
        &self,
        mut options: RequestOptions,
    ) -> Result<HttpBody, NetworkError> {
        options
            .headers
            .retain(|field| !field.name.eq_ignore_ascii_case("accept"));
        options
            .headers
            .push(Field::new("Accept", "text/event-stream"));
        let (mut sender, receiver) = self.http(options, "GET", false, None).await?;
        // 无请求正文，服务端可能在 EOF 前已返回确定错误；仍要读取该结果。
        let _ = sender.finish().await;
        let response = receiver.response().await?;
        if !response.head.is_success() {
            return Err(NetworkError::Status(response.head.status));
        }
        if !response.head.headers.iter().any(|field| {
            field.name.eq_ignore_ascii_case("content-type")
                && field
                    .value
                    .split(';')
                    .next()
                    .is_some_and(|value| value.trim().eq_ignore_ascii_case("text/event-stream"))
        }) {
            return Err(NetworkError::Protocol("服务端没有返回 SSE 内容类型"));
        }
        Ok(response)
    }

    async fn http(
        &self,
        options: RequestOptions,
        method: &str,
        has_body: bool,
        content_length: Option<u64>,
    ) -> Result<(HttpRequestBody, HttpResponseReader), NetworkError> {
        if !has_body && content_length.is_some() {
            return Err(NetworkError::Invalid("无正文时不应设置正文长度"));
        }
        let mut fields = params(options)?;
        fields.insert("method".into(), Value::String(method.into()));
        fields.insert("hasBody".into(), Value::Bool(has_body));
        if let Some(length) = content_length {
            fields.insert("contentLength".into(), json!(length));
        }
        let (sender, receiver) = self.open("request", fields).await?.split();
        Ok((HttpRequestBody(sender), HttpResponseReader(receiver)))
    }
}

fn body_required(size: Option<u64>) -> bool {
    size.is_some_and(|size| size > 0)
}
