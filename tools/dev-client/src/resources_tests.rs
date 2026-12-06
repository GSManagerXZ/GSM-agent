use std::{
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use axum::{Router, body::Body, http::Request};
use futures_util::StreamExt;
use gsm_node_api::{Backend, Identity, ResourceEvents, Resources, proto, serve};
use gsm_runtime_log::{Level, Log};
use prost_reflect::DynamicMessage;
use serde_json::{Value, json};
use tokio::{
    net::TcpListener,
    sync::{Notify, oneshot},
    task::JoinHandle,
    time::timeout,
};
use tonic::{Status, codegen::Service};

use crate::{
    imports::Imports,
    nodes::Nodes,
    rpc::{INVOKE, RESOURCE_WATCH},
    session::Source,
    web,
};

const INSTANCE: &str = "known-instance";
const RUN: &str = "known-run";
const TOKEN_ECHO: &str = "diagnostic";

#[derive(Clone)]
struct Probe {
    node: String,
    private: String,
    opens: Arc<AtomicUsize>,
    dropped: Arc<Notify>,
}

struct DropNotice(Arc<Notify>);
impl Drop for DropNotice {
    fn drop(&mut self) {
        self.0.notify_one();
    }
}

#[tonic::async_trait]
impl Backend for Probe {
    fn node_info(&self) -> Result<proto::NodeInfo, Status> {
        Ok(proto::NodeInfo {
            node_id: self.node.clone(),
            boot_id: "fixture-boot".into(),
            agent_version: "test".into(),
            api_major: 1,
            api_minor: 7,
        })
    }

    async fn capabilities(&self) -> Result<proto::CapabilityList, Status> {
        Ok(proto::CapabilityList {
            plugins: vec![proto::Capability {
                plugin_id: "process.native".into(),
                plugin_version: "test".into(),
                generation: 2,
                actions: ["instance.list", "instance.save", "instance.resources.get"]
                    .into_iter()
                    .map(|name| proto::Action {
                        name: name.into(),
                        ..Default::default()
                    })
                    .collect(),
                streaming_methods: vec![RESOURCE_WATCH.into()],
            }],
        })
    }

    async fn invoke(&self, request: proto::InvokeRequest) -> Result<proto::InvokeReply, Status> {
        let mut instance = json!({"instanceId":INSTANCE,"name":"隔离测试实例","mode":"native","state":"running",
            "run":{"runId":RUN,"mode":"native"},"config":{"mode":"native","program":"fixture-only"}});
        let output = match request.action.as_str() {
            "instance.list" => json!({"instances":[instance]}),
            "instance.save" => {
                let body = request
                    .input
                    .ok_or_else(|| Status::invalid_argument("缺少配置"))?;
                let pool =
                    prost_reflect::DescriptorPool::decode(gsm_node_api::DESCRIPTOR_SET).unwrap();
                let mut input = DynamicMessage::new(
                    pool.get_message_by_name("google.protobuf.Struct").unwrap(),
                );
                input.transcode_from(&body).unwrap();
                let body = serde_json::to_value(input).unwrap();
                instance["config"] = body["config"].clone();
                instance
            }
            _ => return Err(Status::invalid_argument("夹具不执行实例生命周期")),
        };
        let pool = prost_reflect::DescriptorPool::decode(gsm_node_api::DESCRIPTOR_SET).unwrap();
        let body = DynamicMessage::deserialize(
            pool.get_message_by_name("google.protobuf.Struct").unwrap(),
            output,
        )
        .unwrap();
        Ok(proto::InvokeReply {
            request_id: request.request_id,
            plugin_version: "test".into(),
            generation: 2,
            output: Some(body.transcode_to().unwrap()),
            task: None,
        })
    }

    fn resources(&self) -> Option<&dyn Resources> {
        Some(self)
    }
}

#[tonic::async_trait]
impl Resources for Probe {
    async fn watch(&self, request: proto::ResourceWatchRequest) -> Result<ResourceEvents, Status> {
        self.opens.fetch_add(1, Ordering::Relaxed);
        let Some(run) = request.run else {
            return Err(Status::invalid_argument("缺少运行代次"));
        };
        if request.plugin_id != "process.native" || run.instance_id != INSTANCE {
            return Err(Status::not_found("未知实例"));
        }
        if run.run_id == TOKEN_ECHO {
            return Err(Status::unavailable(format!("测试脱敏 {}", self.private)));
        }
        if ![RUN, "wrong-reply"].contains(&run.run_id.as_str()) {
            return Err(Status::not_found("未知代次"));
        }
        let notice = DropNotice(self.dropped.clone());
        let timer = tokio::time::interval(Duration::from_millis(300));
        Ok(Box::pin(futures_util::stream::unfold(
            (notice, timer, run, 0u64),
            |(notice, mut timer, run, count)| async move {
                timer.tick().await;
                let mut actual_run = run.clone();
                if run.run_id == "wrong-reply" {
                    actual_run.run_id = "foreign".into();
                }
                let sample = proto::ResourceReading {
                    run: Some(actual_run),
                    sampled_at_unix_ms: 1_700_000_000_000 + count,
                    cpu_percent: (count != 0).then_some(125.5),
                    memory_bytes: Some(u64::MAX),
                    memory_kind: Some("windows_job_member_private_commit".into()),
                    task_count: Some(0),
                    task_kind: Some("windows_job_active_processes".into()),
                    ..Default::default()
                };
                Some((Ok(sample), (notice, timer, run, count + 1)))
            },
        )))
    }
}

async fn fixture(root: &std::path::Path) -> (Probe, Nodes, oneshot::Sender<()>, JoinHandle<()>) {
    let state = tempfile::tempdir_in(root).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(state.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    let identity = Identity::load_or_create(state.path(), None).unwrap();
    let grpc = TcpListener::bind("127.0.0.1:0").await.unwrap();
    identity
        .publish_access(
            state.path(),
            &format!("https://{}", grpc.local_addr().unwrap()),
        )
        .unwrap();
    let access = gsm_node_api::AccessInfo::from_state(state.path()).unwrap();
    let probe = Probe {
        node: identity.node_id().into(),
        private: access.token.clone(),
        opens: Default::default(),
        dropped: Default::default(),
    };
    let (stop, signal) = oneshot::channel();
    let backend = probe.clone();
    let grpc_task = tokio::spawn(async move {
        serve(grpc, identity, backend, async {
            let _ = signal.await;
        })
        .await
        .unwrap();
    });
    let log = Log::open(root.join("logs"), "resources-probe", Level::Info, 30).unwrap();
    let registry = Nodes::open(
        Some(Source::Entered(access)),
        Imports::new(root.join("imports")).unwrap(),
        log,
    )
    .await
    .unwrap();
    let list = registry.list(None).await.0;
    let session = registry
        .session(
            Uuid::parse_str(
                serde_json::to_value(&list[0]).unwrap()["id"]
                    .as_str()
                    .unwrap(),
            )
            .unwrap(),
        )
        .await
        .unwrap();
    assert!(session.refresh(false, true).await.connected());
    (probe, registry, stop, grpc_task)
}

use uuid::Uuid;
const HOST: &str = "127.0.0.1:9320";

fn frame(run: &str, method: &str, metadata: &str) -> Value {
    json!({"method":method, "deadlineMs":0, "metadata":metadata, "message":json!({"pluginId":"process.native", "run":{"instanceId":INSTANCE,"runId":run}}).to_string()})
}

async fn post(
    router: &mut Router,
    path: &str,
    body: Value,
    permitted: bool,
) -> axum::response::Response {
    router
        .call(
            Request::post(path)
                .header("host", HOST)
                .header(
                    "origin",
                    if permitted {
                        "http://127.0.0.1:9320"
                    } else {
                        "http://outside.invalid"
                    },
                )
                .header("x-gsm-dev-client", "1")
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap()
}

async fn next(body: &mut axum::body::BodyDataStream) -> Value {
    let bytes = timeout(Duration::from_secs(3), body.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

#[tokio::test]
async fn watch_routes_one_authenticated_stream_and_cancels_on_body_drop() {
    let root = tempfile::tempdir().unwrap();
    let (probe, registry, stop, grpc) = fixture(root.path()).await;
    let list = registry.list(None).await.0;
    let id = serde_json::to_value(&list[0]).unwrap();
    let path = format!("/api/nodes/{}/resources", id["id"].as_str().unwrap());
    let (shutdown, signal) = tokio::sync::watch::channel(false);
    let mut router =
        web::router(registry, HOST.into()).layer(axum::Extension(super::Shutdown(signal)));
    assert_eq!(
        post(&mut router, &path, frame(RUN, RESOURCE_WATCH, "{}"), false)
            .await
            .status(),
        403
    );
    for (path, message) in [
        (path.clone(), frame(RUN, INVOKE, "{}")),
        (
            path.clone(),
            frame(
                RUN,
                RESOURCE_WATCH,
                r#"{"authorization":"Bearer override"}"#,
            ),
        ),
        (
            format!("/api/nodes/{}/resources", Uuid::new_v4()),
            frame(RUN, RESOURCE_WATCH, "{}"),
        ),
    ] {
        let reply = next(
            &mut post(&mut router, &path, message, true)
                .await
                .into_body()
                .into_data_stream(),
        )
        .await;
        assert_eq!(reply["type"], "problem");
        assert_eq!(reply["problem"]["phase"], "not_sent");
    }
    assert_eq!(probe.opens.load(Ordering::Relaxed), 0);
    let response = post(&mut router, &path, frame(RUN, RESOURCE_WATCH, "{}"), true).await;
    assert_eq!(response.headers()["cache-control"], "no-store");
    let mut body = response.into_body().into_data_stream();
    assert_eq!(next(&mut body).await["type"], "ready");
    let first = next(&mut body).await;
    assert_eq!(first["reading"]["run"]["runId"], RUN);
    assert_eq!(first["reading"]["memoryBytes"], u64::MAX.to_string());
    assert_eq!(first["reading"]["taskCount"], "0");
    assert!(first["reading"].get("cpuPercent").is_none());
    assert_eq!(next(&mut body).await["reading"]["cpuPercent"], 125.5);
    drop(body);
    timeout(Duration::from_secs(3), probe.dropped.notified())
        .await
        .unwrap();
    assert_eq!(probe.opens.load(Ordering::Relaxed), 1);

    let mut body = post(
        &mut router,
        &path,
        frame("wrong-reply", RESOURCE_WATCH, "{}"),
        true,
    )
    .await
    .into_body()
    .into_data_stream();
    assert_eq!(next(&mut body).await["type"], "ready");
    assert_eq!(next(&mut body).await["problem"]["phase"], "response");
    assert!(body.next().await.is_none());

    let mut body = post(
        &mut router,
        &path,
        frame(TOKEN_ECHO, RESOURCE_WATCH, "{}"),
        true,
    )
    .await
    .into_body()
    .into_data_stream();
    let diagnostic = next(&mut body).await;
    assert_eq!(diagnostic["problem"]["code"], "UNAVAILABLE");
    assert!(!diagnostic.to_string().contains(&probe.private));
    assert!(
        diagnostic["problem"]["reason"]
            .as_str()
            .unwrap()
            .contains("[已隐藏]")
    );
    assert!(body.next().await.is_none());

    let mut bounded = frame(RUN, RESOURCE_WATCH, "{}");
    bounded["deadlineMs"] = json!(150);
    let mut body = post(&mut router, &path, bounded, true)
        .await
        .into_body()
        .into_data_stream();
    assert_eq!(next(&mut body).await["type"], "ready");
    assert_eq!(next(&mut body).await["type"], "reading");
    let deadline = next(&mut body).await;
    assert!(matches!(
        deadline["problem"]["code"].as_str(),
        Some("DEADLINE_EXCEEDED" | "CANCELLED")
    ));
    assert!(body.next().await.is_none());

    let mut body = post(&mut router, &path, frame(RUN, RESOURCE_WATCH, "{}"), true)
        .await
        .into_body()
        .into_data_stream();
    assert_eq!(next(&mut body).await["type"], "ready");
    shutdown.send(true).unwrap();
    assert!(
        timeout(Duration::from_secs(3), body.next())
            .await
            .unwrap()
            .is_none()
    );
    drop(body);
    stop.send(()).unwrap();
    timeout(Duration::from_secs(3), grpc)
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test]
#[ignore = "只进行隔离浏览器验收时启动；没有正式 Agent 或游戏实例"]
async fn browser_resource_probe() {
    let root = tempfile::tempdir().unwrap();
    let (probe, registry, stop, grpc) = fixture(root.path()).await;
    let browser = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let host = browser.local_addr().unwrap().to_string();
    let stop_path = format!("/stop-{}", Uuid::new_v4());
    println!("BROWSER_RESOURCE_URL=http://{host}/");
    println!("BROWSER_RESOURCE_STOP=http://{host}{stop_path}");
    let shutdown = Arc::new(Notify::new());
    let handler = {
        let shutdown = shutdown.clone();
        move || async move {
            shutdown.notify_one();
        }
    };
    let app = web::router(registry, host).route(&stop_path, axum::routing::post(handler));
    axum::serve(browser, app)
        .with_graceful_shutdown(async move {
            tokio::select! {
                _ = shutdown.notified() => {},
                _ = tokio::time::sleep(Duration::from_secs(180)) => {},
            }
        })
        .await
        .unwrap();
    println!(
        "BROWSER_RESOURCE_WATCHES={}",
        probe.opens.load(Ordering::Relaxed)
    );
    stop.send(()).unwrap();
    grpc.await.unwrap();
}
