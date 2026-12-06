use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};

use gsm_node_api::{Backend, Identity, proto, serve};
use gsm_runtime_log::Level;
use serde_json::json;
use tokio::net::TcpListener;
use tonic::Status;

use super::*;

#[derive(Clone)]
struct BackendProbe {
    node: String,
    boot: String,
    count: Arc<AtomicUsize>,
    ready: Arc<AtomicBool>,
}

#[tonic::async_trait]
impl Backend for BackendProbe {
    fn node_info(&self) -> Result<proto::NodeInfo, Status> {
        Ok(proto::NodeInfo {
            node_id: self.node.clone(),
            boot_id: self.boot.clone(),
            agent_version: "transport-test".to_owned(),
            api_major: 1,
            api_minor: 0,
        })
    }

    async fn capabilities(&self) -> Result<proto::CapabilityList, Status> {
        if !self.ready.load(Ordering::Relaxed) {
            return Ok(proto::CapabilityList::default());
        }
        Ok(proto::CapabilityList {
            plugins: vec![proto::Capability {
                plugin_id: "probe.echo".to_owned(),
                plugin_version: "1.2.3".to_owned(),
                generation: 19,
                actions: vec![proto::Action {
                    name: "echo".to_owned(),
                    input_schema: Some(structure(json!({
                        "type": "object", "title": "传输回显", "required": ["text"], "properties": {
                            "text": {"type": "string", "title": "文本", "default": ""},
                            "delayMs": {"type": "integer", "title": "延迟毫秒", "default": 0}
                        }
                    }))),
                    output_schema: None,
                    asynchronous: false,
                    cooperative_cancel: false,
                }],
                streaming_methods: vec![],
            }],
        })
    }

    async fn invoke(&self, request: proto::InvokeRequest) -> Result<proto::InvokeReply, Status> {
        if !self.ready.load(Ordering::Relaxed)
            || request.plugin_id != "probe.echo"
            || request.action != "echo"
        {
            return Err(Status::not_found("测试动作不存在"));
        }
        self.count.fetch_add(1, Ordering::Relaxed);
        assert!(
            request
                .input
                .as_ref()
                .is_some_and(|input| input.fields.contains_key("text"))
        );
        Ok(proto::InvokeReply {
            request_id: request.request_id,
            plugin_version: "1.2.3".into(),
            generation: 19,
            output: request.input,
            task: None,
        })
    }
}

fn structure(value: Value) -> prost_types::Struct {
    let pool = prost_reflect::DescriptorPool::decode(gsm_node_api::DESCRIPTOR_SET).unwrap();
    let descriptor = pool.get_message_by_name("google.protobuf.Struct").unwrap();
    let source = value.to_string();
    let mut input = serde_json::Deserializer::from_str(&source);
    prost_reflect::DynamicMessage::deserialize(descriptor, &mut input)
        .unwrap()
        .transcode_to()
        .unwrap()
}

struct TestServer {
    stop: tokio::sync::oneshot::Sender<()>,
    task: tokio::task::JoinHandle<()>,
}

impl TestServer {
    async fn close(self) {
        self.stop.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(5), self.task)
            .await
            .unwrap()
            .unwrap();
    }
}

async fn start(dir: &std::path::Path, boot: &str) -> (BackendProbe, TestServer) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    let identity = Identity::load_or_create(dir, None).unwrap();
    let port = TcpListener::bind("127.0.0.1:0").await.unwrap();
    identity
        .publish_access(dir, &format!("https://{}", port.local_addr().unwrap()))
        .unwrap();
    let backend = BackendProbe {
        node: identity.node_id().to_owned(),
        boot: boot.to_owned(),
        count: Arc::new(AtomicUsize::new(0)),
        ready: Arc::new(AtomicBool::new(true)),
    };
    let (stop, signal) = tokio::sync::oneshot::channel();
    let task = tokio::spawn({
        let backend = backend.clone();
        async move {
            serve(port, identity, backend, async {
                let _ = signal.await;
            })
            .await
            .unwrap();
        }
    });
    (backend, TestServer { stop, task })
}

fn invocation(request_id: &str, text: &str) -> Frame {
    Frame { method: INVOKE.to_owned(), message: json!({ "requestId": request_id, "pluginId": "probe.echo", "action":"echo", "input":{"text":text,"privateKey":"synthetic"} }).to_string(), metadata: "{\"x-test\":\"alpha\"}".into(), deadline_ms: 3000 }
}

#[tokio::test]
async fn real_tls_dynamic_rpc_refresh_and_reconnect() {
    let dir = tempfile::tempdir().unwrap();
    let (backend, first) = start(dir.path(), "boot-first").await;
    let log = Log::open(dir.path().join("logs"), "dev-client", Level::Debug, 30).unwrap();
    let session = Session::new(Source::State(dir.path().to_owned()), log.clone()).unwrap();
    let access = AccessInfo::from_state(dir.path()).unwrap();
    let endpoint = &access.endpoint;
    let mut wrong_token = access.clone();
    zeroize::Zeroize::zeroize(&mut wrong_token.token);
    wrong_token.token = "other-synthetic-token".into();
    let mut wrong_pin = access.clone();
    wrong_pin.fingerprint = Some("0".repeat(64));
    let credentials = Session::new(Source::Entered(wrong_token), log.clone())
        .unwrap()
        .refresh(false, false)
        .await;
    assert_eq!(credentials.problem.unwrap().code, Some("UNAUTHENTICATED"));
    let certificate = Session::new(Source::Entered(wrong_pin), log)
        .unwrap()
        .refresh(false, false)
        .await;
    assert_eq!(certificate.problem.unwrap().phase, "certificate");
    let initial = session.refresh(false, true).await;
    assert!(initial.connected);
    assert_eq!(initial.node.unwrap()["bootId"], "boot-first");
    assert_eq!(
        initial.capabilities.unwrap()["plugins"][0]["generation"],
        "19"
    );
    let text = "C:\\path space\\hello 'quoted' \"text\"";
    let response = session.send(invocation("r-probe-1", text)).await;
    assert_eq!(response.code, Some("OK"));
    assert_eq!(response.request_id.as_deref(), Some("r-probe-1"));
    assert_eq!(response.response.as_ref().unwrap()["output"]["text"], text);
    assert_eq!(
        response.response.as_ref().unwrap()["output"]["privateKey"],
        "[已隐藏]"
    );
    assert_eq!(backend.count.load(Ordering::Relaxed), 1);
    backend.ready.store(false, Ordering::Relaxed);
    let refreshed = session.refresh(false, true).await;
    assert!(refreshed.capabilities.unwrap().get("plugins").is_none());
    assert_eq!(
        session.send(invocation("r-probe-2", text)).await.code,
        Some("NOT_FOUND")
    );
    let (new_backend, second) = start(dir.path(), "boot-second").await;
    let current = AccessInfo::from_state(dir.path()).unwrap();
    assert_ne!(&current.endpoint, endpoint);
    assert!(current.token == access.token);
    first.close().await;
    let after_restart = session.refresh(false, false).await;
    assert!(after_restart.connected);
    assert_eq!(after_restart.node.unwrap()["bootId"], "boot-second");
    assert_eq!(new_backend.count.load(Ordering::Relaxed), 0);
    assert_eq!(
        session.send(invocation("r-probe-3", text)).await.code,
        Some("OK")
    );
    assert_eq!(new_backend.count.load(Ordering::Relaxed), 1);
    second.close().await;
}

#[tokio::test]
async fn explicit_targets_remain_separate_across_delete_and_restart() {
    use crate::{imports::Imports, nodes::Nodes};
    use std::io::Write;
    use uuid::Uuid;

    let root = tempfile::tempdir().unwrap();
    let first_dir = tempfile::tempdir_in(root.path()).unwrap();
    let second_dir = tempfile::tempdir_in(root.path()).unwrap();
    let (first, first_server) = start(first_dir.path(), "boot-first").await;
    let (second, second_server) = start(second_dir.path(), "boot-second").await;
    let imports = Imports::new(root.path().join("imports")).unwrap();
    let log = Log::open(root.path().join("logs"), "dev-client", Level::Info, 30).unwrap();
    let registry = Nodes::open(None, imports.clone(), log.clone())
        .await
        .unwrap();
    assert!(registry.list(None).await.0.is_empty());

    let write = |name: &str, access: &AccessInfo| {
        let mut file = tempfile::NamedTempFile::new_in(imports.directory()).unwrap();
        file.write_all(&serde_json::to_vec(access).unwrap())
            .unwrap();
        file.persist(imports.directory().join(name)).unwrap();
    };
    let a = AccessInfo::from_state(first_dir.path()).unwrap();
    let b = AccessInfo::from_state(second_dir.path()).unwrap();
    let mut invalid = a.clone();
    invalid.fingerprint = Some("0".repeat(64));
    write("bad.json", &invalid);
    assert_eq!(
        registry
            .import("Bad".into(), "bad.json".into())
            .await
            .err()
            .unwrap()
            .phase,
        "certificate"
    );
    write("first.json", &a);
    write("second.json", &b);
    registry
        .import("First".into(), "first.json".into())
        .await
        .unwrap_or_else(|err| panic!("{}", err.phase));
    registry
        .import("Second".into(), "second.json".into())
        .await
        .unwrap_or_else(|err| panic!("{}", err.phase));
    let (list, snapshot) = registry.list(None).await;
    assert_eq!(list.len(), 2);
    assert!(snapshot.is_none());
    let list = serde_json::to_value(list).unwrap();
    assert!(!list.to_string().contains(&a.token));
    assert!(!list.to_string().contains("first.json"));
    let id = |index: usize| Uuid::parse_str(list[index]["id"].as_str().unwrap()).unwrap();
    let (a_id, b_id) = (id(0), id(1));
    let first_session = registry.session(a_id).await.unwrap();
    let second_session = registry.session(b_id).await.unwrap();
    assert!(registry.list(Some(Uuid::new_v4())).await.1.is_none());
    let (ra, rb) = tokio::join!(
        first_session.send(invocation("r-first", "first")),
        second_session.send(invocation("r-second", "second"))
    );
    assert_eq!(ra.request_id.as_deref(), Some("r-first"));
    assert_eq!(rb.request_id.as_deref(), Some("r-second"));
    assert_eq!(first.count.load(Ordering::Relaxed), 1);
    assert_eq!(second.count.load(Ordering::Relaxed), 1);
    registry
        .remove(a_id)
        .await
        .unwrap_or_else(|_| panic!("remove failed"));
    assert!(registry.session(a_id).await.is_none());
    assert!(registry.session(b_id).await.is_some());
    assert!(imports.access("first.json").is_ok());
    drop(registry);

    // 重启后只恢复未删除引用；旧路由失效，同名导出换成不同节点也不能误派。
    write("second.json", &a);
    let reopened = Nodes::open(None, imports, log).await.unwrap();
    assert!(reopened.session(b_id).await.is_none());
    let (list, _) = reopened.list(None).await;
    assert_eq!(list.len(), 1);
    let list = serde_json::to_value(list).unwrap();
    assert_eq!(list[0]["name"], "Second");
    let restored_id = Uuid::parse_str(list[0]["id"].as_str().unwrap()).unwrap();
    let restored = reopened.session(restored_id).await.unwrap();
    let problem = restored.refresh(true, true).await.problem.unwrap();
    assert_eq!(problem.phase, "identity");
    assert_eq!(
        restored
            .send(invocation("r-blocked", "wrong node"))
            .await
            .phase,
        "not_sent"
    );
    assert_eq!(first.count.load(Ordering::Relaxed), 1);
    assert_eq!(second.count.load(Ordering::Relaxed), 1);
    first_server.close().await;
    second_server.close().await;
}

#[tokio::test]
async fn manual_http_admission_persists_and_removes_one_private_record() {
    use crate::{imports::Imports, nodes::Nodes, web};
    use axum::{
        body::{Body, to_bytes},
        http::{Request, StatusCode},
    };
    use tonic::codegen::Service;

    async fn post(router: &mut axum::Router, path: &str, body: String, same_origin: bool) -> Value {
        let response = router
            .call(
                Request::builder()
                    .method("POST")
                    .uri(path)
                    .header("host", "127.0.0.1:9234")
                    .header(
                        "origin",
                        if same_origin {
                            "http://127.0.0.1:9234"
                        } else {
                            "http://outside.invalid"
                        },
                    )
                    .header("x-gsm-dev-client", "1")
                    .header("content-type", "application/json")
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.headers()["cache-control"], "no-store");
        if !same_origin {
            assert_eq!(response.status(), StatusCode::FORBIDDEN);
            return Value::Null;
        }
        assert_eq!(response.status(), StatusCode::OK);
        serde_json::from_slice(&to_bytes(response.into_body(), 65_536).await.unwrap()).unwrap()
    }

    let root = tempfile::tempdir().unwrap();
    let node_dir = tempfile::tempdir_in(root.path()).unwrap();
    let (backend, server) = start(node_dir.path(), "boot-manual").await;
    let access = AccessInfo::from_state(node_dir.path()).unwrap();
    let imports = Imports::new(root.path().join("imports")).unwrap();
    let logs = root.path().join("logs");
    let log = Log::open(logs.clone(), "dev-client", Level::Info, 30).unwrap();
    let registry = Nodes::open(None, imports.clone(), log.clone())
        .await
        .unwrap();
    let mut router = web::router(registry.clone(), "127.0.0.1:9234".to_owned());
    let manual = "/api/nodes/manual";
    let request = json!({"name":access.endpoint, "endpoint":access.endpoint, "fingerprint":access.fingerprint, "token":access.token});
    assert!(
        post(&mut router, manual, request.to_string(), false)
            .await
            .is_null()
    );
    for (field, value, phase, code) in [
        (
            "token",
            json!("wrong-test-token"),
            "rpc",
            json!("UNAUTHENTICATED"),
        ),
        (
            "fingerprint",
            json!("0".repeat(64)),
            "certificate",
            Value::Null,
        ),
        ("fingerprint", Value::Null, "tls", Value::Null),
        (
            "endpoint",
            json!("https://bad.example/path-secret"),
            "config",
            Value::Null,
        ),
        (
            "token",
            json!("invalid token-secret"),
            "config",
            Value::Null,
        ),
        ("token", json!("z".repeat(4097)), "not_sent", Value::Null),
        ("fingerprint", json!("short-pin"), "not_sent", Value::Null),
    ] {
        let mut invalid = request.clone();
        invalid[field] = value.clone();
        let failed = post(&mut router, manual, invalid.to_string(), true).await;
        assert_eq!(failed["problem"]["phase"], phase);
        assert_eq!(failed["problem"]["code"], code);
        if let Some(secret) = value.as_str() {
            assert!(!failed.to_string().contains(secret));
        }
    }
    let mut missing = request.clone();
    missing.as_object_mut().unwrap().remove("fingerprint");
    let missing = post(&mut router, manual, missing.to_string(), true).await;
    assert_eq!(missing["problem"]["phase"], "not_sent");
    let padded = format!("{}{}", request, " ".repeat(16 * 1024));
    let too_large = post(&mut router, manual, padded, true).await;
    assert_eq!(too_large["problem"]["phase"], "not_sent");
    assert!(!imports.directory().join(".gsm-nodes").exists());
    assert!(registry.list(None).await.0.is_empty());
    let result = post(&mut router, manual, request.to_string(), true).await;
    assert!(result["problem"].is_null());
    assert_eq!(result, json!({"value": null, "problem": null}));

    let directory = imports.directory().join(".gsm-nodes/manual");
    let record = std::fs::read_dir(&directory)
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    #[cfg(windows)]
    {
        use crate::private_windows as acl;
        acl::check(&acl::open_directory(&directory).unwrap(), true).unwrap();
        acl::check(&acl::open_record(&record).unwrap(), false).unwrap();
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&directory).unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert_eq!(
            std::fs::metadata(&record).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
    assert!(imports.available().unwrap().is_empty());
    let mut duplicate = request.clone();
    duplicate["name"] = json!("同节点不同名");
    let failed = post(&mut router, manual, duplicate.to_string(), true).await;
    assert!(
        failed["problem"]["reason"]
            .as_str()
            .unwrap()
            .contains("已经在列表中")
    );
    let failed = post(&mut router, manual, request.to_string(), true).await;
    assert!(
        failed["problem"]["reason"]
            .as_str()
            .unwrap()
            .contains("显示名称已使用")
    );
    assert_eq!(std::fs::read_dir(&directory).unwrap().count(), 1);
    assert_eq!(backend.count.load(Ordering::Relaxed), 0);
    let old = post(&mut router, "/api/view", "{}".to_owned(), true).await;
    assert!(old["snapshot"].is_null());
    let old_id = old["nodes"][0]["id"].as_str().unwrap();
    assert!(!old.to_string().contains(&access.token));
    assert_eq!(old["nodes"][0]["name"], access.endpoint);
    assert!(old["nodes"][0].get("endpoint").is_none());
    assert!(
        !old.to_string()
            .contains(access.fingerprint.as_deref().unwrap())
    );
    drop(router);
    drop(registry);

    let reopened = Nodes::open(None, imports.clone(), log).await.unwrap();
    let mut router = web::router(reopened, "127.0.0.1:9234".to_owned());
    let restored = post(&mut router, "/api/view", "{}".to_owned(), true).await;
    let id = restored["nodes"][0]["id"].as_str().unwrap();
    assert_ne!(old_id, id);
    let connected = post(
        &mut router,
        &format!("/api/nodes/{id}/reconnect"),
        "{}".to_owned(),
        true,
    )
    .await;
    assert_eq!(connected["value"]["node"]["nodeId"], backend.node);
    let response = post(
        &mut router,
        &format!("/api/nodes/{id}/send"),
        json!({"method": INVOKE, "deadlineMs": 3000, "metadata": "{}", "message": json!({
            "pluginId": "probe.echo", "action": "echo", "requestId":"echo-check",
            "input": {"text": format!("{} {} {}", access.endpoint, access.token, access.fingerprint.as_deref().unwrap().to_ascii_uppercase())}
        }).to_string()}).to_string(),
        true,
    ).await;
    assert_eq!(
        response["response"]["output"]["text"],
        format!("{} [已隐藏] [已隐藏]", access.endpoint)
    );
    let removed = post(
        &mut router,
        &format!("/api/nodes/{id}/remove"),
        "{}".to_owned(),
        true,
    )
    .await;
    assert!(removed["problem"].is_null());
    assert_eq!(std::fs::read_dir(&directory).unwrap().count(), 0);
    assert!(!record.exists());
    for file in std::fs::read_dir(logs).unwrap() {
        let text = std::fs::read_to_string(file.unwrap().path()).unwrap();
        assert!(!text.contains(&access.token));
        assert!(!text.contains(&access.endpoint));
        assert!(!text.contains(access.fingerprint.as_deref().unwrap()));
    }
    server.close().await;
}

#[tokio::test]
#[ignore = "仅在浏览器验证时手动启动真实 TLS 传输夹具；不属于正式 Agent"]
async fn browser_transport_probe() {
    let dir = PathBuf::from(
        std::env::var_os("GSM_BROWSER_PROBE_STATE").expect("require private test state"),
    );
    let (_backend, task) = start(&dir, "browser-probe").await;
    println!("浏览器传输测试夹具已就绪");
    tokio::signal::ctrl_c().await.unwrap();
    task.close().await;
}
