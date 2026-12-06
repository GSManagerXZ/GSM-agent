use std::{sync::Arc, time::Duration};

use axum::{
    extract::{
        Path, State, WebSocketUpgrade,
        ws::{Message, WebSocket},
    },
    http::{HeaderMap, StatusCode, header},
    response::Response,
};
use futures_util::{SinkExt, StreamExt};
use prost::Message as ProstMessage;
use prost_reflect::{DescriptorPool, DynamicMessage, MessageDescriptor};
use serde_json::{Value, json};
use tokio::{
    sync::mpsc,
    time::{Instant, timeout, timeout_at},
};
use tokio_stream::wrappers::ReceiverStream;
use tonic::{
    Code, Request, Status,
    client::Grpc,
    codec::{Codec, DecodeBuf, Decoder, EncodeBuf, Encoder},
    codegen::http::uri::PathAndQuery,
};

use crate::{nodes::Nodes, session::Peer};

const SUBPROTOCOL: &str = "gsm-terminal-v1";
const SERVICE_METHOD: &str = "/gsm.agent.v1.TerminalService/Attach";
const MAX_MESSAGE_BYTES: usize = 64 * 1024;
const QUEUE_CAPACITY: usize = 32;
const FIRST_FRAME_TIMEOUT: Duration = Duration::from_secs(10);
const ATTACH_TIMEOUT: Duration = Duration::from_secs(10);
const SEND_TIMEOUT: Duration = Duration::from_secs(5);

/// 将当前明确选定节点的终端流桥接到浏览器 WebSocket。
pub async fn upgrade(
    State(registry): State<Nodes>,
    Path(id): Path<String>,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> Result<Response, StatusCode> {
    require_subprotocol(&headers)?;
    let node_id = uuid::Uuid::parse_str(&id).map_err(|_| StatusCode::BAD_REQUEST)?;
    let session = registry
        .session(node_id)
        .await
        .ok_or(StatusCode::NOT_FOUND)?;
    let peer = session
        .terminal_peer()
        .await
        .ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
    let pool = DescriptorPool::decode(gsm_node_api::DESCRIPTOR_SET)
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    let request_descriptor = pool
        .get_message_by_name("gsm.agent.v1.TerminalRequest")
        .ok_or(StatusCode::INTERNAL_SERVER_ERROR)?;
    let event_descriptor = pool
        .get_message_by_name("gsm.agent.v1.TerminalEvent")
        .ok_or(StatusCode::INTERNAL_SERVER_ERROR)?;
    let codec = TerminalCodec {
        request: request_descriptor,
        event: event_descriptor,
    };

    Ok(ws
        .protocols([SUBPROTOCOL])
        .max_message_size(MAX_MESSAGE_BYTES)
        .max_frame_size(MAX_MESSAGE_BYTES)
        .write_buffer_size(MAX_MESSAGE_BYTES)
        .max_write_buffer_size(2 * MAX_MESSAGE_BYTES)
        .on_upgrade(move |socket| async move {
            bridge(socket, peer, codec).await;
        }))
}

fn require_subprotocol(headers: &HeaderMap) -> Result<(), StatusCode> {
    let values = headers.get_all(header::SEC_WEBSOCKET_PROTOCOL);
    let mut terminal_offers = 0usize;
    for value in values {
        let text = value.to_str().map_err(|_| StatusCode::BAD_REQUEST)?;
        for protocol in text.split(',').map(str::trim) {
            if protocol.is_empty() {
                return Err(StatusCode::BAD_REQUEST);
            }
            if protocol == SUBPROTOCOL {
                terminal_offers += 1;
            }
        }
    }
    (terminal_offers == 1)
        .then_some(())
        .ok_or(StatusCode::BAD_REQUEST)
}

async fn bridge(socket: WebSocket, peer: Arc<Peer>, codec: TerminalCodec) {
    let (mut ws_tx, mut ws_rx) = socket.split();
    let first_deadline = Instant::now() + FIRST_FRAME_TIMEOUT;
    let first = loop {
        match timeout_at(first_deadline, ws_rx.next()).await {
            Ok(Some(Ok(Message::Ping(payload)))) => {
                if !matches!(
                    timeout(SEND_TIMEOUT, ws_tx.send(Message::Pong(payload))).await,
                    Ok(Ok(()))
                ) {
                    return;
                }
            }
            Ok(Some(Ok(Message::Pong(_)))) => {}
            Ok(Some(Ok(Message::Text(text)))) if text.len() <= MAX_MESSAGE_BYTES => break text,
            Ok(Some(Ok(Message::Close(_)))) | Ok(None) | Ok(Some(Err(_))) => return,
            Ok(Some(Ok(_))) => {
                send_status(&mut ws_tx, Code::InvalidArgument).await;
                return;
            }
            Err(_) => {
                send_status(&mut ws_tx, Code::DeadlineExceeded).await;
                return;
            }
        }
    };
    let open = match decode_request(&codec.request, first.as_str()) {
        Ok(message) if frame_kind(&message, &codec.request) == Some("open") => message,
        _ => {
            send_status(&mut ws_tx, Code::InvalidArgument).await;
            return;
        }
    };

    let (tx, rx) = mpsc::channel(QUEUE_CAPACITY);
    if tx.send(open).await.is_err() {
        send_status(&mut ws_tx, Code::Unavailable).await;
        return;
    }

    let request_descriptor = codec.request.clone();
    let mut request = Request::new(ReceiverStream::new(rx));
    peer.connection.authorize(&mut request);
    let opening = timeout(ATTACH_TIMEOUT, async move {
        let mut request_stream =
            Grpc::new(peer.connection.channel()).max_decoding_message_size(MAX_MESSAGE_BYTES);
        request_stream
            .ready()
            .await
            .map_err(|_| Status::unavailable("terminal transport unavailable"))?;
        request_stream
            .streaming(request, PathAndQuery::from_static(SERVICE_METHOD), codec)
            .await
    });
    tokio::pin!(opening);
    let response = loop {
        let frame = tokio::select! {
            result = &mut opening => break result,
            frame = ws_rx.next() => frame,
        };
        match frame {
            Some(Ok(Message::Ping(payload))) => {
                if !matches!(
                    timeout(SEND_TIMEOUT, ws_tx.send(Message::Pong(payload))).await,
                    Ok(Ok(()))
                ) {
                    return;
                }
            }
            Some(Ok(Message::Pong(_))) => (),
            Some(Ok(Message::Close(_))) | None | Some(Err(_)) => return,
            _ => {
                send_status(&mut ws_tx, Code::InvalidArgument).await;
                return;
            }
        }
    };
    let response = match response {
        Ok(Ok(response)) => response,
        Ok(Err(status)) => {
            send_status(&mut ws_tx, status.code()).await;
            return;
        }
        Err(_) => {
            send_status(&mut ws_tx, Code::DeadlineExceeded).await;
            return;
        }
    };
    let mut grpc_rx = response.into_inner();
    let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
    let incoming_stop = stop_rx.clone();
    let incoming_cancel = stop_tx.clone();
    let outgoing_stop = stop_rx;
    let outgoing_cancel = stop_tx.clone();
    let (ws_write_tx, mut ws_write_rx) = mpsc::channel::<Message>(QUEUE_CAPACITY);
    let ws_error_tx = ws_write_tx.clone();
    let ws_control_tx = ws_write_tx.clone();

    let incoming = tokio::spawn(async move {
        let mut stop_rx = incoming_stop;
        let request_descriptor = request_descriptor;
        loop {
            let next = tokio::select! {
                _ = stop_rx.changed() => break,
                item = ws_rx.next() => item,
            };
            match next {
                Some(Ok(Message::Close(_))) | None => break,
                Some(Ok(Message::Ping(payload))) => {
                    if ws_control_tx.try_send(Message::Pong(payload)).is_err() {
                        break;
                    }
                }
                Some(Ok(Message::Pong(_))) => {}
                Some(Err(_)) => {
                    let _ = ws_error_tx.try_send(status_message(Code::InvalidArgument));
                    break;
                }
                Some(Ok(Message::Text(text))) if text.len() <= MAX_MESSAGE_BYTES => {
                    let frame = decode_request(&request_descriptor, text.as_str());
                    match frame {
                        Ok(message)
                            if matches!(
                                frame_kind(&message, &request_descriptor),
                                Some("input" | "resize")
                            ) =>
                        {
                            match timeout(SEND_TIMEOUT, tx.send(message)).await {
                                Ok(Ok(())) => {}
                                _ => break,
                            }
                        }
                        _ => {
                            let _ = queue_ws_message(
                                &ws_error_tx,
                                status_message(Code::InvalidArgument),
                            )
                            .await;
                            break;
                        }
                    }
                }
                _ => {
                    let _ = ws_error_tx.try_send(status_message(Code::InvalidArgument));
                    break;
                }
            }
        }
        let _ = incoming_cancel.send(true);
    });

    let outgoing = tokio::spawn(async move {
        let mut stop_rx = outgoing_stop;
        loop {
            let next = tokio::select! {
                _ = stop_rx.changed() => break,
                item = grpc_rx.message() => item,
            };
            match next {
                Ok(Some(event)) => {
                    let value = match serde_json::to_value(&event) {
                        Ok(value) => value,
                        Err(_) => {
                            let _ = queue_ws_message(&ws_write_tx, status_message(Code::Internal))
                                .await;
                            break;
                        }
                    };
                    if !queue_ws_message(
                        &ws_write_tx,
                        Message::Text(json!({"event": value}).to_string().into()),
                    )
                    .await
                    {
                        break;
                    }
                }
                Ok(None) => {
                    let _ = queue_ws_message(&ws_write_tx, status_message(Code::Ok)).await;
                    break;
                }
                Err(status) => {
                    let _ = queue_ws_message(&ws_write_tx, status_message(status.code())).await;
                    break;
                }
            }
        }
        let _ = outgoing_cancel.send(true);
    });

    while let Some(message) = ws_write_rx.recv().await {
        match timeout(SEND_TIMEOUT, ws_tx.send(message)).await {
            Ok(Ok(())) => {}
            _ => break,
        }
    }
    let _ = stop_tx.send(true);
    incoming.abort();
    outgoing.abort();
}

fn frame_kind(message: &DynamicMessage, descriptor: &MessageDescriptor) -> Option<&'static str> {
    ["open", "input", "resize"].into_iter().find_map(|name| {
        descriptor
            .get_field_by_name(name)
            .filter(|field| message.has_field(field))
            .map(|_| name)
    })
}

fn decode_request(descriptor: &MessageDescriptor, text: &str) -> Result<DynamicMessage, ()> {
    let value: Value = serde_json::from_str(text).map_err(|_| ())?;
    if !value.is_object() {
        return Err(());
    }
    let mut deserializer = serde_json::Deserializer::from_str(text);
    DynamicMessage::deserialize(descriptor.clone(), &mut deserializer).map_err(|_| ())
}

async fn queue_ws_message(sender: &mpsc::Sender<Message>, message: Message) -> bool {
    matches!(
        timeout(SEND_TIMEOUT, sender.send(message)).await,
        Ok(Ok(()))
    )
}

async fn send_status<S>(sink: &mut S, code: Code)
where
    S: futures_util::Sink<Message> + Unpin,
{
    let _ = timeout(SEND_TIMEOUT, sink.send(status_message(code))).await;
}

fn status_message(code: Code) -> Message {
    let reason = match code {
        Code::Ok => "终端流已结束",
        Code::InvalidArgument => "终端请求无效",
        Code::Unauthenticated | Code::PermissionDenied => "节点拒绝了终端请求",
        Code::NotFound => "终端会话不存在",
        Code::Unavailable => "节点终端当前不可用",
        Code::Unimplemented => "节点未提供终端流",
        Code::DeadlineExceeded => "终端请求超时",
        Code::Cancelled => "终端连接已取消",
        _ => "终端请求失败",
    };
    Message::Text(
        json!({"status": {"code": code as i32, "reason": reason}})
            .to_string()
            .into(),
    )
}

struct TerminalCodec {
    request: MessageDescriptor,
    event: MessageDescriptor,
}
struct TerminalEncoder;
struct TerminalDecoder(MessageDescriptor);

impl Codec for TerminalCodec {
    type Encode = DynamicMessage;
    type Decode = DynamicMessage;
    type Encoder = TerminalEncoder;
    type Decoder = TerminalDecoder;
    fn encoder(&mut self) -> Self::Encoder {
        TerminalEncoder
    }
    fn decoder(&mut self) -> Self::Decoder {
        TerminalDecoder(self.event.clone())
    }
}
impl Encoder for TerminalEncoder {
    type Item = DynamicMessage;
    type Error = Status;
    fn encode(&mut self, item: Self::Item, dst: &mut EncodeBuf<'_>) -> Result<(), Self::Error> {
        item.encode(dst)
            .map_err(|_| Status::internal("terminal frame encode failed"))
    }
}
impl Decoder for TerminalDecoder {
    type Item = DynamicMessage;
    type Error = Status;
    fn decode(&mut self, src: &mut DecodeBuf<'_>) -> Result<Option<Self::Item>, Self::Error> {
        DynamicMessage::decode(self.0.clone(), src)
            .map(Some)
            .map_err(|_| Status::internal("terminal frame decode failed"))
    }
}

#[cfg(test)]
#[path = "terminal_tests.rs"]
mod tests;
