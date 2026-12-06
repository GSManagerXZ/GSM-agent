use axum::{
    Json, Router,
    body::Body,
    extract::{DefaultBodyLimit, Path, Request, State, rejection::JsonRejection},
    http::{HeaderMap, HeaderValue, Method, StatusCode, header},
    middleware::{self, Next},
    response::{Html, Response},
    routing::{get, post},
};
use gsm_node_api::AccessInfo;
use serde::{Deserialize, Deserializer, Serialize};
use uuid::Uuid;

use crate::{
    nodes::{Nodes, Summary, missing_node},
    rpc::{Frame, Method as RpcMethod, Reply},
    session::Snapshot,
};

const INDEX: &str = include_str!("../web/index.html");
const CSS: &str = include_str!("../web/style.css");
const JS: &str = include_str!("../web/app.js");
const NODES_JS: &str = include_str!("../web/nodes.js");
const SCHEMA: &str = include_str!("../web/schema.js");
const PLUGIN_MANAGEMENT_JS: &str = include_str!("../web/plugin-management.js");
const PACKAGE_MAINTENANCE_JS: &str = include_str!("../web/package-maintenance.js");
const PACKAGE_PROTOCOL_JS: &str = include_str!("../web/package-protocol.mjs");
const INSTANCES_JS: &str = include_str!("../web/instances.js");
const RESOURCES_JS: &str = include_str!("../web/resources.mjs");
const INSTANCE_RESOURCES_JS: &str = include_str!("../web/instance-resources.js");
const FILES_JS: &str = include_str!("../web/files.js");
const FILE_PROTOCOL_JS: &str = include_str!("../web/file-protocol.mjs");
const FILES_CSS: &str = include_str!("../web/files.css");
const DOWNLOAD_WORKER: &str = include_str!("../web/download-worker.js");
const TERMINAL_JS: &str = include_str!("../web/terminal.js");
const TERMINAL_CSS: &str = include_str!("../web/terminal.css");
const XTERM_JS: &str = include_str!("../web/vendor/xterm/lib/xterm.js");
const XTERM_CSS: &str = include_str!("../web/vendor/xterm/css/xterm.css");
const FIT_JS: &str = include_str!("../web/vendor/xterm-fit/lib/addon-fit.js");
const JAVASCRIPT: &str = "text/javascript; charset=utf-8";
const STYLESHEET: &str = "text/css; charset=utf-8";

pub fn router(nodes: Nodes, host: String) -> Router {
    Router::new()
        .route("/", get(|| async { Html(INDEX) }))
        .route(
            "/style.css",
            get(|| async { ([(header::CONTENT_TYPE, "text/css; charset=utf-8")], CSS) }),
        )
        .route(
            "/app.js",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
                    JS,
                )
            }),
        )
        .route(
            "/nodes.js",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
                    NODES_JS,
                )
            }),
        )
        .route(
            "/schema.js",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
                    SCHEMA,
                )
            }),
        )
        .route(
            "/plugin-management.js",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
                    PLUGIN_MANAGEMENT_JS,
                )
            }),
        )
        .route(
            "/package-maintenance.js",
            get(|| async { ([(header::CONTENT_TYPE, JAVASCRIPT)], PACKAGE_MAINTENANCE_JS) }),
        )
        .route(
            "/package-protocol.mjs",
            get(|| async { ([(header::CONTENT_TYPE, JAVASCRIPT)], PACKAGE_PROTOCOL_JS) }),
        )
        .route(
            "/instances.js",
            get(|| async { ([(header::CONTENT_TYPE, JAVASCRIPT)], INSTANCES_JS) }),
        )
        .route(
            "/resources.mjs",
            get(|| async { ([(header::CONTENT_TYPE, JAVASCRIPT)], RESOURCES_JS) }),
        )
        .route(
            "/instance-resources.js",
            get(|| async { ([(header::CONTENT_TYPE, JAVASCRIPT)], INSTANCE_RESOURCES_JS) }),
        )
        .route(
            "/terminal.js",
            get(|| async { ([(header::CONTENT_TYPE, JAVASCRIPT)], TERMINAL_JS) }),
        )
        .route(
            "/terminal.css",
            get(|| async { ([(header::CONTENT_TYPE, STYLESHEET)], TERMINAL_CSS) }),
        )
        .route(
            "/vendor/xterm.js",
            get(|| async { ([(header::CONTENT_TYPE, JAVASCRIPT)], XTERM_JS) }),
        )
        .route(
            "/vendor/xterm.css",
            get(|| async { ([(header::CONTENT_TYPE, STYLESHEET)], XTERM_CSS) }),
        )
        .route(
            "/vendor/addon-fit.js",
            get(|| async { ([(header::CONTENT_TYPE, JAVASCRIPT)], FIT_JS) }),
        )
        .route(
            "/files.js",
            get(|| async { ([(header::CONTENT_TYPE, JAVASCRIPT)], FILES_JS) }),
        )
        .route(
            "/file-protocol.mjs",
            get(|| async { ([(header::CONTENT_TYPE, JAVASCRIPT)], FILE_PROTOCOL_JS) }),
        )
        .route(
            "/files.css",
            get(|| async { ([(header::CONTENT_TYPE, STYLESHEET)], FILES_CSS) }),
        )
        .route(
            "/download-worker.js",
            get(|| async { ([(header::CONTENT_TYPE, JAVASCRIPT)], DOWNLOAD_WORKER) }),
        )
        .route(
            "/direct-download/{ticket}",
            get(|| async { StatusCode::NO_CONTENT }),
        )
        .route("/api/nodes/{node}/terminal", get(crate::terminal::upgrade))
        .route("/health", get(|| async { "gsm-dev-client\n" }))
        .route("/api/view", post(view))
        .route("/api/import-files", post(import_files))
        .route("/api/nodes/import", post(import))
        .route(
            "/api/nodes/manual",
            post(manual).layer(DefaultBodyLimit::max(16 * 1024)),
        )
        .route("/api/nodes/{node}/remove", post(remove))
        .route("/api/nodes/{node}/refresh", post(refresh))
        .route("/api/nodes/{node}/reconnect", post(reconnect))
        .route("/api/nodes/{node}/send", post(send))
        .route("/api/nodes/{node}/resources", post(crate::resources::watch))
        .layer(DefaultBodyLimit::max(1024 * 1024))
        .layer(middleware::from_fn_with_state(
            SameOrigin {
                origin: format!("http://{host}"),
                host,
            },
            local_only,
        ))
        .with_state(nodes)
}

#[derive(Clone)]
struct SameOrigin {
    host: String,
    origin: String,
}

fn permitted(method: &Method, headers: &HeaderMap, expected: &SameOrigin, websocket: bool) -> bool {
    let exact = |name, value: &str| {
        let mut values = headers.get_all(name).iter();
        values
            .next()
            .is_some_and(|actual| actual.as_bytes() == value.as_bytes())
            && values.next().is_none()
    };
    if !exact("host", &expected.host) {
        return false;
    }
    let same_origin = || {
        exact("origin", &expected.origin)
            && (!headers.contains_key("sec-fetch-site") || exact("sec-fetch-site", "same-origin"))
    };
    if websocket {
        method == Method::GET && same_origin()
    } else if method == Method::POST {
        same_origin() && exact("x-gsm-dev-client", "1")
    } else {
        method == Method::GET || method == Method::HEAD
    }
}

async fn local_only(State(expected): State<SameOrigin>, request: Request, next: Next) -> Response {
    let websocket = request.uri().path().starts_with("/api/nodes/")
        && request.uri().path().ends_with("/terminal");
    let mut response = if permitted(request.method(), request.headers(), &expected, websocket) {
        next.run(request).await
    } else {
        Response::builder()
            .status(StatusCode::FORBIDDEN)
            .body(Body::empty())
            .expect("valid response")
    };
    let headers = response.headers_mut();
    for (key, value) in [
        (
            "content-security-policy",
            // xterm 动态生成 style；页面与下载 Worker 均按已连接节点模式验证直连票据。
            // 节点可在页面内切换，CSP 允许其配置的 HTTP(S) 连接，不替代票据校验。
            "default-src 'none'; script-src 'self'; style-src 'self'; style-src-elem 'self' 'unsafe-inline'; connect-src 'self' https: http:; worker-src 'self'; base-uri 'none'; form-action 'none'; frame-ancestors 'none'",
        ),
        ("x-content-type-options", "nosniff"),
        ("cross-origin-resource-policy", "same-origin"),
        ("referrer-policy", "no-referrer"),
        ("cache-control", "no-store"),
    ] {
        headers.insert(key, HeaderValue::from_static(value));
    }
    response
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct View {
    methods: Vec<RpcMethod>,
    nodes: Vec<Summary>,
    snapshot: Option<Snapshot>,
    import_directory: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ViewRequest {
    node_id: Option<String>,
}

async fn view(
    State(registry): State<Nodes>,
    Json(request): Json<ViewRequest>,
) -> Result<Json<View>, StatusCode> {
    let id = request
        .node_id
        .as_deref()
        .map(Uuid::parse_str)
        .transpose()
        .map_err(|_| StatusCode::BAD_REQUEST)?;
    let (nodes, snapshot) = registry.list(id).await;
    Ok(Json(View {
        methods: registry.methods().list(),
        nodes,
        snapshot,
        import_directory: registry.import_directory(),
    }))
}

#[derive(Serialize)]
struct Update<T> {
    value: Option<T>,
    problem: Option<Reply>,
}

impl<T> From<Result<T, Reply>> for Update<T> {
    fn from(result: Result<T, Reply>) -> Self {
        match result {
            Ok(value) => Self {
                value: Some(value),
                problem: None,
            },
            Err(problem) => Self {
                value: None,
                problem: Some(problem),
            },
        }
    }
}

async fn import_files(State(registry): State<Nodes>) -> Json<Update<Vec<String>>> {
    Json(registry.available().await.map_err(Reply::local).into())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ImportRequest {
    name: String,
    file: String,
}

async fn import(
    State(registry): State<Nodes>,
    body: Result<Json<ImportRequest>, JsonRejection>,
) -> Json<Update<()>> {
    let result = match body {
        Ok(Json(body)) => {
            registry
                .import(body.name.trim().to_owned(), body.file)
                .await
        }
        Err(_) => Err(Reply::local("导入请求只能包含显示名称和接入文件名")),
    };
    Json(result.into())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ManualRequest {
    name: String,
    endpoint: String,
    #[serde(deserialize_with = "nullable_fingerprint")]
    fingerprint: Option<String>,
    #[serde(deserialize_with = "secret_string")]
    token: zeroize::Zeroizing<String>,
}

fn secret_string<'de, D: Deserializer<'de>>(
    value: D,
) -> Result<zeroize::Zeroizing<String>, D::Error> {
    String::deserialize(value).map(zeroize::Zeroizing::new)
}

fn nullable_fingerprint<'de, D: Deserializer<'de>>(value: D) -> Result<Option<String>, D::Error> {
    Option::deserialize(value)
}

async fn manual(
    State(registry): State<Nodes>,
    body: Result<Json<ManualRequest>, JsonRejection>,
) -> Json<Update<()>> {
    let result = match body {
        Ok(Json(mut body)) => {
            registry
                .manual(
                    body.name.trim().to_owned(),
                    AccessInfo {
                        endpoint: body.endpoint,
                        fingerprint: body.fingerprint,
                        token: std::mem::take(&mut *body.token),
                    },
                )
                .await
        }
        // Serde 的错误可能夹带用户输入，不向网页或日志转发。
        Err(_) => Err(Reply::local(
            "手填请求应仅含名称、节点地址、证书指纹（可为 null）和令牌，且不得超过 16 KiB",
        )),
    };
    Json(result.into())
}

async fn remove(State(registry): State<Nodes>, Path(id): Path<String>) -> Json<Update<()>> {
    let result = match Uuid::parse_str(&id) {
        Ok(id) => registry.remove(id).await,
        Err(_) => Err(missing_node()),
    };
    Json(result.into())
}

async fn refresh(State(registry): State<Nodes>, Path(id): Path<String>) -> Json<Update<Snapshot>> {
    Json(refresh_target(registry, id, false).await.into())
}

async fn reconnect(
    State(registry): State<Nodes>,
    Path(id): Path<String>,
) -> Json<Update<Snapshot>> {
    Json(refresh_target(registry, id, true).await.into())
}

async fn refresh_target(
    registry: Nodes,
    id: String,
    force_connect: bool,
) -> Result<Snapshot, Reply> {
    let session = registry
        .session(Uuid::parse_str(&id).map_err(|_| missing_node())?)
        .await
        .ok_or_else(missing_node)?;
    Ok(session.refresh(force_connect, true).await)
}

async fn send(
    State(registry): State<Nodes>,
    Path(id): Path<String>,
    headers: HeaderMap,
    body: Result<Json<Frame>, JsonRejection>,
) -> Json<Reply> {
    let Ok(Json(frame)) = body else {
        return Json(Reply::local("本地请求封装无效，或超过 1 MiB；未发送"));
    };
    let Ok(id) = Uuid::parse_str(&id) else {
        return Json(missing_node());
    };
    match registry.session(id).await {
        // 查找完成即固定 Session；另一个标签页的选择或移除不改变这个目标。
        Some(session) => {
            let hide_ticket = frame.method == crate::rpc::CREATE_TRANSFER
                && !headers
                    .get("x-gsm-direct-transfer")
                    .is_some_and(|value| value == "1");
            let mut reply = if frame.method == crate::rpc::BEGIN_PACKAGE_UPLOAD
                && headers
                    .get("x-gsm-package-upload")
                    .is_some_and(|value| value == "1")
            {
                session.send_package_grant(frame).await
            } else {
                session.send(frame).await
            };
            if hide_ticket {
                if let Some(response) = reply
                    .response
                    .as_mut()
                    .and_then(serde_json::Value::as_object_mut)
                {
                    response.remove("httpsUrl");
                }
            }
            Json(reply)
        }
        None => Json(missing_node()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn websocket_upgrade_requires_explicit_same_origin() {
        let expected = SameOrigin {
            host: "127.0.0.1:9320".into(),
            origin: "http://127.0.0.1:9320".into(),
        };
        let mut headers = HeaderMap::new();
        headers.insert(header::HOST, HeaderValue::from_static("127.0.0.1:9320"));
        assert!(!permitted(&Method::GET, &headers, &expected, true));
        headers.insert(
            header::ORIGIN,
            HeaderValue::from_static("http://other.invalid"),
        );
        assert!(!permitted(&Method::GET, &headers, &expected, true));
        headers.insert(
            header::ORIGIN,
            HeaderValue::from_static("http://127.0.0.1:9320"),
        );
        assert!(permitted(&Method::GET, &headers, &expected, true));
        assert!(!permitted(&Method::POST, &headers, &expected, true));
        headers.insert("sec-fetch-site", HeaderValue::from_static("cross-site"));
        assert!(!permitted(&Method::GET, &headers, &expected, true));
        headers.insert("sec-fetch-site", HeaderValue::from_static("same-origin"));
        headers.append(
            header::ORIGIN,
            HeaderValue::from_static("http://127.0.0.1:9320"),
        );
        assert!(!permitted(&Method::GET, &headers, &expected, true));
    }

    #[test]
    fn rejects_rebinding_cross_origin_and_simple_posts() {
        let expected = SameOrigin {
            host: "127.0.0.1:9320".into(),
            origin: "http://127.0.0.1:9320".into(),
        };
        let mut headers = HeaderMap::new();
        headers.insert(
            header::HOST,
            HeaderValue::from_static("rebound.invalid:9320"),
        );
        assert!(!permitted(&Method::GET, &headers, &expected, false));
        headers.insert(header::HOST, HeaderValue::from_static("127.0.0.1:9320"));
        assert!(permitted(&Method::GET, &headers, &expected, false));
        assert!(!permitted(&Method::POST, &headers, &expected, false));
        headers.insert(
            header::ORIGIN,
            HeaderValue::from_static("http://other.invalid"),
        );
        headers.insert("x-gsm-dev-client", HeaderValue::from_static("1"));
        assert!(!permitted(&Method::POST, &headers, &expected, false));
        headers.insert(
            header::ORIGIN,
            HeaderValue::from_static("http://127.0.0.1:9320"),
        );
        assert!(permitted(&Method::POST, &headers, &expected, false));
        headers.insert("sec-fetch-site", HeaderValue::from_static("cross-site"));
        assert!(!permitted(&Method::POST, &headers, &expected, false));
        headers.insert("sec-fetch-site", HeaderValue::from_static("same-origin"));
        headers.append(header::HOST, HeaderValue::from_static("127.0.0.1:9320"));
        assert!(!permitted(&Method::POST, &headers, &expected, false));
    }
}
