use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use futures_util::StreamExt;
use gsm_node_api::{
    AccessInfo, Backend, Identity, PackageMaintenance, TaskManagement, TransferBody, TransferGrant,
    proto, serve,
};
use gsm_runtime_log::{Level, Log};
use serde_json::{Value, json};
use tokio::{
    net::TcpListener,
    sync::{Notify, oneshot},
};
use tonic::Status;
use uuid::Uuid;

use crate::{imports::Imports, nodes::Nodes, session::Source, web};

const UPLOAD: &str = "a98f744c39434f06a05ba610c02abcfd";
const TICKET: &str = "e8122a4d4fb94aff86486936dc45470a";
const PREPARE: &str = "42f14101-0d93-4476-8288-858cdf312082";
const APPLY: &str = "083d417a-1b63-403d-af8c-98818255300e";
const SHA: &str = "246db95d0c57099490a520a96f3e2fe9b4a58148811ae6a79f0516c5e8a04f65";
const OWNER: &str = "@package-maintenance";
const KEY: &str = "trusted-isolated-fixture";

#[derive(Clone)]
struct Probe {
    endpoint: String,
    node: String,
    upload_size: Arc<AtomicUsize>,
    received: Arc<AtomicUsize>,
    prepara: Arc<Mutex<String>>,
    apply: Arc<Mutex<Option<(String, Vec<String>)>>>,
    queried: Arc<AtomicUsize>,
}

fn object(value: Value) -> prost_types::Struct {
    let pool = prost_reflect::DescriptorPool::decode(gsm_node_api::DESCRIPTOR_SET).unwrap();
    prost_reflect::DynamicMessage::deserialize(
        pool.get_message_by_name("google.protobuf.Struct").unwrap(),
        value,
    )
    .unwrap()
    .transcode_to()
    .unwrap()
}

fn task(
    id: &str,
    action: &str,
    request: String,
    state: proto::TaskState,
    output: Option<Value>,
) -> proto::TaskStatus {
    proto::TaskStatus {
        task_id: id.into(),
        plugin_id: OWNER.into(),
        action: action.into(),
        request_id: request,
        state: state as i32,
        output: output.map(object),
        ..Default::default()
    }
}

#[tonic::async_trait]
impl Backend for Probe {
    fn node_info(&self) -> Result<proto::NodeInfo, Status> {
        Ok(proto::NodeInfo {
            node_id: self.node.clone(),
            boot_id: "package-test-boot".into(),
            agent_version: "fixture".into(),
            api_major: 1,
            api_minor: 8,
        })
    }
    async fn capabilities(&self) -> Result<proto::CapabilityList, Status> {
        Ok(proto::CapabilityList::default())
    }
    async fn invoke(&self, _: proto::InvokeRequest) -> Result<proto::InvokeReply, Status> {
        Err(Status::unimplemented("夹具无业务插件"))
    }
    fn package_maintenance(&self) -> Option<&dyn PackageMaintenance> {
        Some(self)
    }
    fn task_management(&self) -> Option<&dyn TaskManagement> {
        Some(self)
    }
}

#[tonic::async_trait]
impl PackageMaintenance for Probe {
    fn endpoint(&self) -> &str {
        &self.endpoint
    }
    fn policy(&self) -> Result<proto::PackagePolicy, Status> {
        Ok(proto::PackagePolicy {
            max_archive_bytes: 1024 * 1024,
            supports_agent_update: true,
            trusted_key_ids: vec![],
            accepts_unsigned_archives: true,
            trusted_file_bundle_sha256: vec![],
            plugin_signing: Some(proto::PluginSigningPolicy {
                version: 1,
                trusted_key_id: KEY.into(),
                allow_unsigned: false,
                unsigned_locked: false,
                core_update_supported: true,
            }),
            offline_only: false,
            container_managed: false,
        })
    }
    async fn begin_upload(
        &self,
        request: proto::BeginPackageUploadRequest,
    ) -> Result<TransferGrant, Status> {
        if request.request_id.is_empty()
            || request.size == 0
            || self.received.load(Ordering::Relaxed) != 0
        {
            return Err(Status::failed_precondition(
                "夹具仅允许单次已指定大小的上传",
            ));
        }
        self.upload_size
            .store(request.size as usize, Ordering::Relaxed);
        Ok(TransferGrant {
            id: UPLOAD.into(),
            ticket: TICKET.into(),
            expires_at_unix_seconds: 2_000_000_000,
        })
    }
    async fn get_upload(
        &self,
        request: proto::TransferQuery,
    ) -> Result<proto::PackageUpload, Status> {
        let total = self.upload_size.load(Ordering::Relaxed) as u64;
        if request.transfer_id != UPLOAD || total == 0 {
            return Err(Status::not_found("原上传 ID 不存在"));
        }
        let bytes = self.received.load(Ordering::Relaxed) as u64;
        let complete = bytes == total;
        Ok(proto::PackageUpload {
            transfer: Some(proto::TransferStatus {
                transfer_id: UPLOAD.into(),
                state: if complete {
                    proto::TransferState::Complete
                } else {
                    proto::TransferState::Ready
                } as i32,
                bytes_transferred: bytes,
                total_size: Some(total),
                error: String::new(),
            }),
            archive_sha256: complete.then(|| SHA.into()),
        })
    }
    async fn prepare(
        &self,
        request: proto::PreparePackageRequest,
    ) -> Result<proto::TaskStatus, Status> {
        if request.upload_id != UPLOAD || self.received.load(Ordering::Relaxed) == 0 {
            return Err(Status::failed_precondition("未完整接收"));
        }
        let mut log = self.prepara.lock().unwrap();
        if !log.is_empty() {
            return Err(Status::already_exists("预览重复提交"));
        }
        *log = request.request_id.clone();
        Ok(task(
            PREPARE,
            "package.prepare",
            request.request_id,
            proto::TaskState::Queued,
            None,
        ))
    }
    async fn apply(
        &self,
        request: proto::ApplyPackageRequest,
    ) -> Result<proto::TaskStatus, Status> {
        if request.preparation_task_id != PREPARE
            || request.archive_sha256 != SHA
            || request.component_ids != ["demo.echo"]
        {
            return Err(Status::invalid_argument("应用参数不匹配浏览器显式选择"));
        }
        let mut log = self.apply.lock().unwrap();
        if log.is_some() {
            return Err(Status::already_exists("应用重复提交"));
        }
        *log = Some((request.request_id, request.component_ids));
        // 模拟维护过程中提交回执丢失；只能经原提交键 / 任务 ID 找回。
        Err(Status::unavailable("夹具模拟应用受理后断线"))
    }
    async fn upload(
        &self,
        id: String,
        ticket: String,
        length: Option<u64>,
        body: TransferBody,
    ) -> Result<(), Status> {
        if id != UPLOAD
            || ticket != TICKET
            || length != Some(self.upload_size.load(Ordering::Relaxed) as u64)
        {
            return Err(Status::invalid_argument("票据或归档长度不匹配"));
        }
        let mut bytes = 0;
        let mut body = body.into_data_stream();
        while let Some(chunk) = body.next().await {
            bytes += chunk
                .map_err(|_| Status::cancelled("浏览器上传中断"))?
                .len();
        }
        self.received.fetch_add(bytes, Ordering::Relaxed);
        Ok(())
    }
}

#[tonic::async_trait]
impl TaskManagement for Probe {
    async fn get_task(&self, request: proto::GetTaskRequest) -> Result<proto::TaskStatus, Status> {
        use proto::get_task_request::Lookup;
        let Some(lookup) = request.lookup else {
            return Err(Status::invalid_argument("缺少原任务"));
        };
        match lookup {
            Lookup::TaskId(id) if id == PREPARE => Ok(task(
                PREPARE,
                "package.prepare",
                self.prepara.lock().unwrap().clone(),
                proto::TaskState::Succeeded,
                Some(json!({
                    "uploadId":UPLOAD, "archiveSha256":SHA, "signatureStatus":"verified", "publisherKeyId":KEY,
                    "components":[{"id":"gsm-agent","kind":"agent","version":"2.0","currentVersion":"1.0","selectable":true},
                        {"id":"demo.echo","kind":"plugin","version":"1.1","currentVersion":"1.0","selectable":true},
                        {"id":"demo.other","kind":"plugin","version":"2.0","currentVersion":null,"selectable":true},
                        {"id":"executor","kind":"fileExecutor","version":"1.0","currentVersion":null,"selectable":false,"problem":"通过本机安装入口更新"}]
                })),
            )),
            other => {
                let log = self.apply.lock().unwrap();
                let Some((request_id, ids)) = log.as_ref() else {
                    return Err(Status::not_found("应用尚未提交"));
                };
                match other {
                    Lookup::TaskId(id) if id == APPLY => {}
                    Lookup::SubmissionKey(key)
                        if key.plugin_id == OWNER
                            && key.action == "package.apply"
                            && key.request_id == *request_id => {}
                    _ => return Err(Status::not_found("不是原任务或原提交键")),
                }
                let queries = self.queried.fetch_add(1, Ordering::Relaxed);
                let (state, output) = if queries == 0 {
                    (proto::TaskState::Running, None)
                } else {
                    (
                        proto::TaskState::Succeeded,
                        Some(json!({"applied":ids,"agentRestarted":false,"archiveSha256":SHA})),
                    )
                };
                Ok(task(
                    APPLY,
                    "package.apply",
                    request_id.clone(),
                    state,
                    output,
                ))
            }
        }
    }
    async fn cancel_task(&self, _: proto::CancelTaskRequest) -> Result<proto::TaskStatus, Status> {
        Err(Status::unimplemented("夹具不取消任务"))
    }
}

#[tokio::test]
#[ignore = "只在隔离浏览器验收时启动；未连接正式节点"]
async fn browser_package_probe() {
    let root = tempfile::tempdir().unwrap();
    let state = tempfile::tempdir_in(root.path()).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(state.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    let identity = Identity::load_or_create_plaintext(state.path()).unwrap();
    let grpc = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", grpc.local_addr().unwrap());
    identity.publish_access(state.path(), &endpoint).unwrap();
    let probe = Probe {
        endpoint,
        node: identity.node_id().into(),
        upload_size: Default::default(),
        received: Default::default(),
        prepara: Default::default(),
        apply: Default::default(),
        queried: Default::default(),
    };
    let (stop, signal) = oneshot::channel();
    let backend = probe.clone();
    let remote = tokio::spawn(async move {
        serve(grpc, identity, backend, async {
            let _ = signal.await;
        })
        .await
        .unwrap();
    });
    let log = Log::open(root.path().join("logs"), "package-probe", Level::Info, 30).unwrap();
    let registry = Nodes::open(
        Some(Source::Entered(
            AccessInfo::from_state(state.path()).unwrap(),
        )),
        Imports::new(root.path().join("imports")).unwrap(),
        log,
    )
    .await
    .unwrap();
    let route_id = serde_json::to_value(&registry.list(None).await.0[0]).unwrap()["id"]
        .as_str()
        .unwrap()
        .parse::<Uuid>()
        .unwrap();
    assert!(
        registry
            .session(route_id)
            .await
            .unwrap()
            .refresh(false, true)
            .await
            .connected()
    );
    let archive = root.path().join("fixture.zip");
    std::fs::write(&archive, b"isolation fixture not an executable package").unwrap();
    let browser = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let host = browser.local_addr().unwrap().to_string();
    let stop_path = format!("/stop-{}", Uuid::new_v4());
    println!("PACKAGE_BROWSER_URL=http://{host}/");
    println!("PACKAGE_BROWSER_STOP=http://{host}{stop_path}");
    println!("PACKAGE_FIXTURE_ARCHIVE={}", archive.display());
    let shutdown = Arc::new(Notify::new());
    let stop_http = shutdown.clone();
    let app = web::router(registry, host).route(
        &stop_path,
        axum::routing::post(move || async move {
            stop_http.notify_one();
        }),
    );
    axum::serve(browser, app).with_graceful_shutdown(async move {
        tokio::select! { _ = shutdown.notified() => {}, _ = tokio::time::sleep(Duration::from_secs(300)) => {} }
    }).await.unwrap();
    println!(
        "PACKAGE_BYTES={} APPLIED={:?} QUERIES={}",
        probe.received.load(Ordering::Relaxed),
        probe.apply.lock().unwrap().as_ref().map(|(_, ids)| ids),
        probe.queried.load(Ordering::Relaxed)
    );
    stop.send(()).unwrap();
    remote.await.unwrap();
}
