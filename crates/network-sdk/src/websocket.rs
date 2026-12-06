use crate::model::{BUFFERED_BYTES, CHUNK_BYTES, decode, head, kind, params};
use crate::{NetworkClient, NetworkError, RequestOptions, ResponseHead};
use gsm_plugin_sdk::{BridgeMessage, BridgeReceiver, BridgeSender};
use serde::Deserialize;
use serde_json::json;

pub enum WebSocketMessage {
    Text(String),
    Binary(Vec<u8>),
    Close { code: u16, reason: String },
}

pub struct WebSocket {
    pub head: ResponseHead,
    pub subprotocol: String,
    sender: WebSocketSender,
    receiver: WebSocketReceiver,
}

pub struct WebSocketSender {
    stream: BridgeSender,
    writing: bool,
    closing: bool,
}

pub struct WebSocketReceiver {
    stream: BridgeReceiver,
    pending: Option<Pending>,
    closed: bool,
}

struct Pending {
    text: bool,
    size: usize,
    data: Vec<u8>,
}

#[derive(Deserialize)]
struct Ready {
    subprotocol: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct MessageInfo {
    message_type: String,
    size: usize,
}

#[derive(Deserialize)]
struct CloseInfo {
    code: u16,
    reason: String,
}

impl NetworkClient {
    pub async fn connect_ws(
        &self,
        options: RequestOptions,
        subprotocols: Vec<String>,
    ) -> Result<WebSocket, NetworkError> {
        let mut fields = params(options)?;
        fields.insert("subprotocols".into(), json!(subprotocols));
        let mut stream = self.open("websocket", fields).await?;
        let head = head(stream.recv().await?)?;
        if head.status != 101 {
            return Err(NetworkError::Status(head.status));
        }
        let ready = match stream.recv().await? {
            Some(BridgeMessage::Event(event)) if kind(&event) == Some("wsReady") => {
                decode::<Ready>(event, "WebSocket 握手缺少结果")?
            }
            _ => return Err(NetworkError::Protocol("WebSocket 握手缺少结果")),
        };
        let (sender, receiver) = stream.split();
        Ok(WebSocket {
            head,
            subprotocol: ready.subprotocol,
            sender: WebSocketSender {
                stream: sender,
                writing: false,
                closing: false,
            },
            receiver: WebSocketReceiver {
                stream: receiver,
                pending: None,
                closed: false,
            },
        })
    }
}

impl WebSocket {
    pub fn split(self) -> (WebSocketSender, WebSocketReceiver) {
        (self.sender, self.receiver)
    }

    pub async fn send(&mut self, message: WebSocketMessage) -> Result<(), NetworkError> {
        self.sender.send(message).await
    }

    pub async fn recv(&mut self) -> Result<Option<WebSocketMessage>, NetworkError> {
        self.receiver.recv().await
    }
}

impl WebSocketSender {
    pub async fn send(&mut self, message: WebSocketMessage) -> Result<(), NetworkError> {
        if self.writing || self.closing {
            return Err(NetworkError::Invalid(
                "WebSocket 已关闭或上次消息未发送完整",
            ));
        }
        let (message_type, body) = match message {
            WebSocketMessage::Text(text) => ("text", text.into_bytes()),
            WebSocketMessage::Binary(data) => ("binary", data),
            WebSocketMessage::Close { code, reason } => {
                if !(code == 1000
                    || (1001..=1014).contains(&code) && ![1004, 1005, 1006].contains(&code)
                    || (3000..=4999).contains(&code))
                    || reason.len() > 123
                {
                    return Err(NetworkError::Invalid("WebSocket 关闭码或原因长度无效"));
                }
                self.closing = true;
                self.stream
                    .send_event(object(
                        json!({"type":"wsClose","code":code,"reason":reason}),
                    ))
                    .await?;
                return Ok(());
            }
        };
        if body.len() > BUFFERED_BYTES {
            return Err(NetworkError::Limit);
        }
        self.writing = true;
        self.stream
            .send_event(object(
                json!({"type":"wsMessage","messageType":message_type,"size":body.len()}),
            ))
            .await?;
        for chunk in body.chunks(CHUNK_BYTES) {
            self.stream.send_data(chunk.to_vec()).await?;
        }
        self.writing = false;
        Ok(())
    }
}

impl WebSocketReceiver {
    pub async fn recv(&mut self) -> Result<Option<WebSocketMessage>, NetworkError> {
        loop {
            if self
                .pending
                .as_ref()
                .is_some_and(|part| part.data.len() == part.size)
            {
                let part = self.pending.take().expect("完整消息处于接收中");
                return if part.text {
                    String::from_utf8(part.data)
                        .map(|text| Some(WebSocketMessage::Text(text)))
                        .map_err(|_| NetworkError::Protocol("WebSocket 文本不是 UTF-8"))
                } else {
                    Ok(Some(WebSocketMessage::Binary(part.data)))
                };
            }
            match self.stream.recv().await? {
                Some(BridgeMessage::Data(data)) if !self.closed => {
                    let pending = self
                        .pending
                        .as_mut()
                        .ok_or(NetworkError::Protocol("WebSocket 数据缺少消息头"))?;
                    if data.len() > pending.size - pending.data.len() {
                        return Err(NetworkError::Protocol("WebSocket 数据超过声明长度"));
                    }
                    pending.data.extend_from_slice(&data);
                }
                Some(BridgeMessage::Event(event))
                    if !self.closed
                        && self.pending.is_none()
                        && kind(&event) == Some("wsMessage") =>
                {
                    let info = decode::<MessageInfo>(event, "WebSocket 消息头无效")?;
                    if info.size > BUFFERED_BYTES {
                        return Err(NetworkError::Limit);
                    }
                    let text = match info.message_type.as_str() {
                        "text" => true,
                        "binary" => false,
                        _ => return Err(NetworkError::Protocol("WebSocket 消息类型无效")),
                    };
                    self.pending = Some(Pending {
                        text,
                        size: info.size,
                        data: Vec::with_capacity(info.size),
                    });
                }
                Some(BridgeMessage::Event(event))
                    if !self.closed
                        && self.pending.is_none()
                        && kind(&event) == Some("wsClose") =>
                {
                    let result = decode::<CloseInfo>(event, "WebSocket 关闭事件无效")?;
                    self.closed = true;
                    return Ok(Some(WebSocketMessage::Close {
                        code: result.code,
                        reason: result.reason,
                    }));
                }
                Some(BridgeMessage::Eof) if self.pending.is_none() => self.closed = true,
                None if self.pending.is_none() => {
                    self.closed = true;
                    return Ok(None);
                }
                _ => {
                    return Err(NetworkError::Protocol(
                        "WebSocket 正文提前结束或消息顺序无效",
                    ));
                }
            }
        }
    }
}

fn object(value: serde_json::Value) -> gsm_plugin_sdk::Object {
    let serde_json::Value::Object(object) = value else {
        unreachable!("固定消息只使用对象")
    };
    object
}
