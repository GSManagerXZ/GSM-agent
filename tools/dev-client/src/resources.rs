use std::convert::Infallible;

use axum::{
    Extension, Json,
    body::{Body, Bytes},
    extract::{Path, State, rejection::JsonRejection},
    http::header,
    response::{IntoResponse, Response},
};
use futures_util::StreamExt;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::{
    nodes::{Nodes, missing_node},
    rpc::{Frame, Reply},
    session::Peer,
};

#[derive(Clone)]
pub(crate) struct Shutdown(pub tokio::sync::watch::Receiver<bool>);

pub async fn watch(
    State(registry): State<Nodes>,
    Path(id): Path<String>,
    shutdown: Option<Extension<Shutdown>>,
    body: Result<Json<Frame>, JsonRejection>,
) -> Response {
    match prepare(registry, id, body).await {
        Ok((request, peer)) => {
            let run = request.stream_run();
            // HTTP 响应体独占 gRPC 流；浏览器关闭或取消时直接释放，不另起后台订阅。
            let initial = async move {
                match request.start_stream(&peer.connection).await {
                    Ok((stream, deadline)) => (
                        line(json!({"type":"ready"})),
                        Some((stream, deadline, peer, run)),
                    ),
                    Err(reply) => (problem(reply, &peer), None),
                }
            };
            let frames = futures_util::stream::once(initial).flat_map(|(first, state)| {
                let samples = futures_util::stream::unfold(state, |state| async move {
                    let (mut stream, deadline, peer, run) = state?;
                    let next = match deadline {
                        Some(deadline) => match tokio::time::timeout_at(deadline, stream.message())
                            .await
                        {
                            Ok(result) => result.map_err(|status| Reply::stream_status(&status)),
                            Err(_) => Err(Reply::stream_timeout()),
                        },
                        None => stream
                            .message()
                            .await
                            .map_err(|status| Reply::stream_status(&status)),
                    };
                    Some(match next {
                        Ok(Some(message)) => match serde_json::to_value(message) {
                            Ok(value) if run.is_some() && value.get("run") == run.as_ref() => {
                                let mut reply = Reply::local("");
                                reply.response = Some(value);
                                peer.redact(&mut reply);
                                (
                                    line(json!({"type":"reading", "reading":reply.response})),
                                    Some((stream, deadline, peer, run)),
                                )
                            }
                            _ => (
                                problem(
                                    Reply::failure(
                                        "response",
                                        None,
                                        "资源样本的运行代次不匹配，已关闭订阅",
                                        false,
                                    ),
                                    &peer,
                                ),
                                None,
                            ),
                        },
                        Ok(None) => (line(json!({"type":"end"})), None),
                        Err(reply) => (problem(reply, &peer), None),
                    })
                });
                futures_util::StreamExt::chain(futures_util::stream::iter([first]), samples)
            });
            let shutdown = async move {
                if let Some(Extension(Shutdown(mut signal))) = shutdown {
                    let _ = signal.wait_for(|stopped| *stopped).await;
                } else {
                    std::future::pending::<()>().await;
                }
            };
            response(Body::from_stream(frames.take_until(shutdown)))
        }
        Err(reply) => {
            let frame = line(json!({"type":"problem", "problem":reply}));
            response(Body::from(frame.expect("infallible frame")))
        }
    }
}

async fn prepare(
    registry: Nodes,
    id: String,
    body: Result<Json<Frame>, JsonRejection>,
) -> Result<(crate::rpc::Prepared, std::sync::Arc<Peer>), Reply> {
    let Json(frame) = body.map_err(|_| Reply::local("资源订阅请求封装无效；未发送"))?;
    let id = Uuid::parse_str(&id).map_err(|_| missing_node())?;
    let session = registry.session(id).await.ok_or_else(missing_node)?;
    session.prepare_stream(frame).await
}

fn response(body: Body) -> Response {
    (
        [(header::CONTENT_TYPE, "application/x-ndjson; charset=utf-8")],
        body,
    )
        .into_response()
}

fn problem(mut reply: Reply, peer: &Peer) -> Result<Bytes, Infallible> {
    peer.redact(&mut reply);
    line(json!({"type":"problem", "problem":reply}))
}

#[cfg(test)]
#[path = "resources_tests.rs"]
mod tests;

fn line(value: Value) -> Result<Bytes, Infallible> {
    let mut bytes = value.to_string().into_bytes();
    bytes.push(b'\n');
    Ok(Bytes::from(bytes))
}
