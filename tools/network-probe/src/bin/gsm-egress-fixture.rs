use anyhow::{Context, Result, ensure};
use bytes::Bytes;
use futures_util::stream;
use gsm_network_probe::{
    CHUNK_SIZE, CONTENT, DATA_SIZE, RECEIPT_HEADER, SSE_EVENTS, fill_data, fixture_digest,
};
use http_body_util::{BodyExt, Full, StreamBody, combinators::UnsyncBoxBody};
use hyper::{
    Method, Request, Response, StatusCode,
    body::{Frame, Incoming},
    header,
    server::conn::http1,
    service::service_fn,
};
use hyper_util::rt::TokioIo;
use sha2::{Digest, Sha256};
use std::{io, net::SocketAddr, sync::Arc, time::Duration};
use tokio::{
    net::TcpListener,
    sync::Semaphore,
    time::{sleep, timeout},
};

type Body = UnsyncBoxBody<Bytes, io::Error>;
const DEFAULT_ADDRESS: &str = "127.0.0.1:38761";
const CONNECTION_LIMIT: usize = 16;
const CONNECTION_TIME: Duration = Duration::from_secs(60);

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let mut args = std::env::args().skip(1);
    let argument = args.next();
    if matches!(argument.as_deref(), Some("-h" | "--help")) {
        println!(
            "gsm-egress-fixture [LOOPBACK_ADDRESS]\n默认 {DEFAULT_ADDRESS}；使用端口 0 时自动分配。"
        );
        return Ok(());
    }
    ensure!(args.next().is_none(), "仅接受一个回环地址参数");
    let address: SocketAddr = argument
        .as_deref()
        .unwrap_or(DEFAULT_ADDRESS)
        .parse()
        .context("无效的 IP:端口")?;
    ensure!(address.ip().is_loopback(), "测试夹具只可监听回环接口");
    let listener = TcpListener::bind(address)
        .await
        .context("无法绑定测试夹具地址")?;
    println!("{}", listener.local_addr()?);
    let permits = Arc::new(Semaphore::new(CONNECTION_LIMIT));
    let stop = tokio::signal::ctrl_c();
    tokio::pin!(stop);
    loop {
        let (socket, _) = tokio::select! {
            result = listener.accept() => result?,
            result = &mut stop => { result?; break; }
        };
        let Ok(permit) = permits.clone().try_acquire_owned() else {
            continue;
        };
        tokio::spawn(async move {
            let _permit = permit;
            let connection = http1::Builder::new()
                .keep_alive(false)
                .serve_connection(TokioIo::new(socket), service_fn(route));
            let _ = timeout(CONNECTION_TIME, connection).await;
        });
    }
    Ok(())
}

async fn route(request: Request<Incoming>) -> Result<Response<Body>, io::Error> {
    if request.uri().query().is_some()
        || request.uri().scheme().is_some()
        || request.uri().authority().is_some()
    {
        return Ok(response(StatusCode::BAD_REQUEST, full_bytes(b"")));
    }
    let result = match (request.method(), request.uri().path()) {
        (&Method::GET, "/status") => response(StatusCode::OK, full_bytes(CONTENT)),
        (&Method::GET, "/reject") => response(StatusCode::UNPROCESSABLE_ENTITY, full_bytes(b"")),
        (&Method::GET, "/sse")
            if request
                .headers()
                .get(header::ACCEPT)
                .is_some_and(|value| value == "text/event-stream") =>
        {
            sse()
        }
        (&Method::GET, "/sse") => response(StatusCode::NOT_ACCEPTABLE, full_bytes(b"")),
        (&Method::GET, "/download") => download(true, false),
        (&Method::GET, "/download-unknown") => download(false, false),
        (&Method::GET, "/download-truncated") => download(true, true),
        (&Method::PUT, "/upload-reject") => {
            response(StatusCode::UNPROCESSABLE_ENTITY, full_bytes(b""))
        }
        (&Method::PUT, "/upload") => upload(request.into_body(), false).await?,
        (&Method::PUT, "/upload-lost-receipt") => upload(request.into_body(), true).await?,
        _ => response(StatusCode::NOT_FOUND, full_bytes(b"")),
    };
    Ok(result)
}

fn download(known: bool, truncate: bool) -> Response<Body> {
    let chunks = stream::unfold(0usize, move |offset| async move {
        if truncate && offset == CHUNK_SIZE {
            // 首块应实际离开服务器，再使正文流中断；保留原 Content-Length。
            sleep(Duration::from_millis(80)).await;
            return Some((Err(io::Error::other("fixture body interrupted")), DATA_SIZE));
        }
        if offset >= DATA_SIZE {
            return None;
        }
        let amount = (DATA_SIZE - offset).min(CHUNK_SIZE);
        let mut bytes = vec![0; amount];
        fill_data(offset, &mut bytes);
        Some((Ok(Frame::data(Bytes::from(bytes))), offset + amount))
    });
    let mut response = response(StatusCode::OK, StreamBody::new(chunks).boxed_unsync());
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        header::HeaderValue::from_static("application/octet-stream"),
    );
    if known {
        response.headers_mut().insert(
            header::CONTENT_LENGTH,
            header::HeaderValue::from(DATA_SIZE as u64),
        );
    }
    response
}

fn sse() -> Response<Body> {
    let events = stream::unfold(0usize, |index| async move {
        let event = SSE_EVENTS.get(index)?;
        if index != 0 {
            sleep(Duration::from_millis(30)).await;
        }
        Some((Ok(Frame::data(Bytes::from_static(event))), index + 1))
    });
    let mut response = response(StatusCode::OK, StreamBody::new(events).boxed_unsync());
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        header::HeaderValue::from_static("text/event-stream"),
    );
    response
}

async fn upload(mut body: Incoming, lose_receipt: bool) -> Result<Response<Body>, io::Error> {
    let mut count = 0usize;
    let mut hash = Sha256::new();
    while let Some(frame) = body.frame().await {
        let frame = frame.map_err(io::Error::other)?;
        if let Ok(data) = frame.into_data() {
            if data.len() > DATA_SIZE - count {
                return Ok(response(StatusCode::PAYLOAD_TOO_LARGE, full_bytes(b"")));
            }
            count += data.len();
            hash.update(data);
        }
    }
    let hash: [u8; 32] = hash.finalize().into();
    if count != DATA_SIZE || hash != fixture_digest() {
        return Ok(response(StatusCode::UNPROCESSABLE_ENTITY, full_bytes(b"")));
    }
    if lose_receipt {
        // 完整校验正文后故意不发 HTTP 回执；不在远端持久化测试数据。
        return Err(io::Error::other("fixture receipt not sent"));
    }
    let mut result = response(StatusCode::CREATED, full_bytes(b""));
    result.headers_mut().insert(
        RECEIPT_HEADER,
        header::HeaderValue::from_str(&hex::encode(hash)).expect("hex digest is a valid header"),
    );
    Ok(result)
}

fn full_bytes(bytes: &'static [u8]) -> Body {
    Full::new(Bytes::from_static(bytes))
        .map_err(|never| match never {})
        .boxed_unsync()
}

fn response(status: StatusCode, body: Body) -> Response<Body> {
    let mut response = Response::new(body);
    *response.status_mut() = status;
    response
}
