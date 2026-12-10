use std::{
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use gsm_node_api::{
    AccessInfo, Backend, ConfiguredTls, ConnectError, Connection, DESCRIPTOR_SET, Identity,
    PLUGIN_MANAGEMENT_METHODS, PluginManagement, R1_METHODS, TASK_METHODS, TaskManagement,
    Terminal, TerminalEvents, proto, serve,
};
use prost::Message;
use tokio::{net::TcpListener, sync::oneshot, time::timeout};
use tonic::{Code, Request, Status, metadata::MetadataValue};

struct TestBackend(Arc<AtomicUsize>);

#[tonic::async_trait]
impl Backend for TestBackend {
    fn node_info(&self) -> Result<proto::NodeInfo, Status> {
        self.0.fetch_add(1, Ordering::Relaxed);
        Ok(proto::NodeInfo {
            node_id: "demo-node".into(),
            ..Default::default()
        })
    }
    async fn capabilities(&self) -> Result<proto::CapabilityList, Status> {
        self.0.fetch_add(1, Ordering::Relaxed);
        Ok(proto::CapabilityList::default())
    }
    async fn invoke(&self, req: proto::InvokeRequest) -> Result<proto::InvokeReply, Status> {
        self.0.fetch_add(1, Ordering::Relaxed);
        Ok(proto::InvokeReply {
            request_id: req.request_id,
            output: req.input,
            ..Default::default()
        })
    }

    fn plugin_management(&self) -> Option<&dyn PluginManagement> {
        Some(self)
    }

    fn task_management(&self) -> Option<&dyn TaskManagement> {
        Some(self)
    }

    fn terminal(&self) -> Option<&dyn Terminal> {
        Some(self)
    }
}

#[tonic::async_trait]
impl Terminal for TestBackend {
    async fn attach(
        &self,
        _: tonic::Streaming<proto::TerminalRequest>,
    ) -> Result<TerminalEvents, Status> {
        Err(Status::unimplemented("无就绪插件"))
    }
}

#[tonic::async_trait]
impl TaskManagement for TestBackend {
    async fn get_task(&self, req: proto::GetTaskRequest) -> Result<proto::TaskStatus, Status> {
        self.0.fetch_add(1, Ordering::Relaxed);
        use proto::get_task_request::Lookup;
        match req.lookup {
            Some(Lookup::TaskId(task_id)) => Ok(proto::TaskStatus {
                task_id,
                state: proto::TaskState::Queued as i32,
                ..Default::default()
            }),
            Some(Lookup::SubmissionKey(key)) => Ok(proto::TaskStatus {
                plugin_id: key.plugin_id,
                action: key.action,
                request_id: key.request_id,
                state: proto::TaskState::Queued as i32,
                ..Default::default()
            }),
            None => Err(Status::invalid_argument("缺少任务查询条件")),
        }
    }

    async fn cancel_task(
        &self,
        req: proto::CancelTaskRequest,
    ) -> Result<proto::TaskStatus, Status> {
        self.0.fetch_add(1, Ordering::Relaxed);
        Ok(proto::TaskStatus {
            task_id: req.task_id,
            state: proto::TaskState::Cancelled as i32,
            ..Default::default()
        })
    }
}

#[tonic::async_trait]
impl PluginManagement for TestBackend {
    async fn list_plugins(&self) -> Result<proto::PluginInventory, Status> {
        Ok(proto::PluginInventory {
            supports_reload: true,
            supports_config_edit: true,
            installed: vec![proto::InstalledPlugin {
                has_editable_config: true,
                ..Default::default()
            }],
            ..Default::default()
        })
    }

    async fn install_plugin(
        &self,
        _: proto::InstallPluginRequest,
    ) -> Result<proto::PluginMutationReply, Status> {
        Err(Status::unimplemented("未提供安装"))
    }

    async fn set_plugin_enabled(
        &self,
        _: proto::SetPluginEnabledRequest,
    ) -> Result<proto::PluginMutationReply, Status> {
        Err(Status::unimplemented("未提供启停"))
    }

    async fn force_stop_plugin(
        &self,
        _: proto::ForceStopPluginRequest,
    ) -> Result<proto::PluginMutationReply, Status> {
        Err(Status::unimplemented("未提供强停"))
    }

    async fn uninstall_plugin(
        &self,
        _: proto::UninstallPluginRequest,
    ) -> Result<proto::PluginMutationReply, Status> {
        Err(Status::unimplemented("未提供卸载"))
    }

    async fn reload_plugin(
        &self,
        req: proto::ReloadPluginRequest,
    ) -> Result<proto::PluginMutationReply, Status> {
        self.0.fetch_add(1, Ordering::Relaxed);
        assert_eq!(req.plugin_id, "demo.plugin");
        Ok(proto::PluginMutationReply {
            request_id: req.request_id,
            applied: true,
            installed: Some(proto::InstalledPlugin {
                custom_reload: true,
                generation: Some(3),
                ..Default::default()
            }),
            problem: None,
        })
    }

    async fn get_plugin_config(
        &self,
        req: proto::GetPluginConfigRequest,
    ) -> Result<proto::GetPluginConfigReply, Status> {
        self.0.fetch_add(1, Ordering::Relaxed);
        let (json_text, fields) = if req.plugin_id == "demo.empty" {
            ("", vec![])
        } else {
            (
                CONFIG_TEXT,
                vec![proto::PluginConfigField {
                    key: "limit".into(),
                    json_value: "9007199254740993".into(),
                }],
            )
        };
        Ok(proto::GetPluginConfigReply {
            plugin_id: req.plugin_id,
            revision: "config-a".into(),
            json_text: Some(json_text.into()),
            mode: proto::PluginConfigMode::SaveOnly as i32,
            form_available: !fields.is_empty(),
            fields,
        })
    }

    async fn save_plugin_config(
        &self,
        req: proto::SavePluginConfigRequest,
    ) -> Result<proto::SavePluginConfigReply, Status> {
        self.0.fetch_add(1, Ordering::Relaxed);
        assert_eq!(req.plugin_id, "demo.plugin");
        assert_eq!(req.json_text.as_deref(), Some(CONFIG_TEXT));
        if req.expected_revision != "config-a" {
            return Err(Status::failed_precondition("配置版本已变化，请重新读取"));
        }
        Ok(proto::SavePluginConfigReply {
            request_id: req.request_id,
            installed: Some(proto::InstalledPlugin {
                has_editable_config: true,
                ..Default::default()
            }),
            revision: Some("config-b".into()),
            outcome: proto::PluginConfigOutcome::Saved as i32,
            message: None,
        })
    }
}

const CONFIG_TEXT: &str = "{\n  \"limit\": 9007199254740993\n}";

fn state_dir() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    dir
}

#[test]
fn descriptor_has_r1_and_future_contracts() {
    let set = prost_types::FileDescriptorSet::decode(DESCRIPTOR_SET).unwrap();
    let gsm = set
        .file
        .iter()
        .find(|f| f.package() == "gsm.agent.v1")
        .unwrap();
    for (service, method) in R1_METHODS
        .iter()
        .chain(PLUGIN_MANAGEMENT_METHODS)
        .chain(TASK_METHODS)
    {
        let service = service.rsplit('.').next().unwrap();
        let desc = gsm.service.iter().find(|s| s.name() == service).unwrap();
        let method = desc.method.iter().find(|m| m.name() == *method).unwrap();
        assert!(!method.server_streaming() && !method.client_streaming());
    }
    let management = gsm
        .service
        .iter()
        .find(|s| s.name() == "PluginManagementService")
        .unwrap();
    let reload = management
        .method
        .iter()
        .find(|m| m.name() == "ReloadPlugin")
        .unwrap();
    assert_eq!(reload.input_type(), ".gsm.agent.v1.ReloadPluginRequest");
    assert_eq!(reload.output_type(), ".gsm.agent.v1.PluginMutationReply");
    let fields = |name| {
        &gsm.message_type
            .iter()
            .find(|m| m.name() == name)
            .unwrap()
            .field
    };
    assert_eq!(
        fields("ReloadPluginRequest")
            .iter()
            .map(|f| (f.name(), f.number(), f.r#type()))
            .collect::<Vec<_>>(),
        [
            (
                "request_id",
                1,
                prost_types::field_descriptor_proto::Type::String
            ),
            (
                "plugin_id",
                2,
                prost_types::field_descriptor_proto::Type::String
            ),
        ],
    );
    for (message, field, number) in [
        ("PluginInventory", "supports_reload", 7),
        ("InstalledPlugin", "custom_reload", 9),
        ("PluginInventory", "supports_config_edit", 8),
        ("InstalledPlugin", "has_editable_config", 10),
    ] {
        let field = fields(message).iter().find(|f| f.name() == field).unwrap();
        assert_eq!(field.number(), number);
        assert_eq!(
            field.r#type(),
            prost_types::field_descriptor_proto::Type::Bool
        );
    }
    assert!(
        fields("InstalledPlugin")
            .iter()
            .all(|f| !f.name().starts_with("config_"))
    );
    let old_inventory = proto::PluginInventory::decode(&[][..]).unwrap();
    assert!(!old_inventory.supports_reload);
    assert!(!old_inventory.supports_config_edit);
    assert!(
        !proto::InstalledPlugin::decode(&[][..])
            .unwrap()
            .has_editable_config
    );
    assert!(
        gsm.service
            .iter()
            .any(|s| s.name() == "FileTransferService")
    );
    assert!(
        set.file
            .iter()
            .any(|f| f.name() == "google/protobuf/struct.proto")
    );
}

#[test]
fn identity_is_stable_and_contact_is_replaced() {
    let dir = state_dir();
    let identity = Identity::load_or_create(dir.path(), None).unwrap();
    let node = identity.node_id().to_owned();
    identity
        .publish_access(dir.path(), "https://127.0.0.1:2000")
        .unwrap();
    let first = AccessInfo::from_state(dir.path()).unwrap();
    drop(identity);
    let identity = Identity::load_or_create(dir.path(), None).unwrap();
    assert_eq!(node, identity.node_id());
    identity
        .publish_access(dir.path(), "https://127.0.0.1:2001")
        .unwrap();
    let second = AccessInfo::from_state(dir.path()).unwrap();
    assert!(first.token == second.token);
    assert_eq!(first.fingerprint, second.fingerprint);
    assert_eq!(second.endpoint, "https://127.0.0.1:2001");
    assert!(!format!("{second:?}").contains(&second.token));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.path().join(gsm_node_api::CONNECTION_INFO_FILE);
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(matches!(
            AccessInfo::from_state(dir.path()),
            Err(gsm_node_api::StateError::NotPrivate)
        ));
        assert!(matches!(
            identity.publish_access(dir.path(), "https://127.0.0.1:2001"),
            Err(gsm_node_api::StateError::NotPrivate)
        ));
    }
}

#[test]
fn rotating_identity_token_preserves_node_id_and_tls_material() {
    let dir = state_dir();
    let identity = Identity::load_or_create(dir.path(), None).unwrap();
    let node_id = identity.node_id().to_owned();
    identity
        .publish_access(dir.path(), "https://127.0.0.1:2000")
        .unwrap();
    let before: serde_json::Value =
        serde_json::from_slice(&std::fs::read(dir.path().join("node-identity.json")).unwrap())
            .unwrap();
    let previous = AccessInfo::from_state(dir.path()).unwrap();
    drop(identity);

    Identity::rotate_token(dir.path()).unwrap();
    let after: serde_json::Value =
        serde_json::from_slice(&std::fs::read(dir.path().join("node-identity.json")).unwrap())
            .unwrap();
    assert_eq!(after["nodeId"], before["nodeId"]);
    assert_eq!(after["certificatePem"], before["certificatePem"]);
    assert_eq!(after["privateKeyPem"], before["privateKeyPem"]);
    assert_ne!(after["token"], before["token"]);
    assert_ne!(
        AccessInfo::from_state(dir.path()).unwrap().token,
        previous.token
    );

    let rotated = Identity::load_or_create(dir.path(), None).unwrap();
    assert_eq!(rotated.node_id(), node_id);
    rotated
        .publish_access(dir.path(), "https://127.0.0.1:2000")
        .unwrap();
    let current = AccessInfo::from_state(dir.path()).unwrap();
    assert_ne!(current.token, previous.token);
    assert_eq!(current.fingerprint, previous.fingerprint);
    assert_eq!(current.endpoint, previous.endpoint);
}

#[test]
fn resigning_self_signed_tls_preserves_node_id_and_token_and_updates_fingerprint() {
    let dir = state_dir();
    let identity = Identity::load_or_create(dir.path(), None).unwrap();
    let node_id = identity.node_id().to_owned();
    identity
        .publish_access(dir.path(), "https://127.0.0.1:2000")
        .unwrap();
    let before_access = AccessInfo::from_state(dir.path()).unwrap();
    let before: serde_json::Value =
        serde_json::from_slice(&std::fs::read(dir.path().join("node-identity.json")).unwrap())
            .unwrap();
    drop(identity);

    Identity::resign_self_signed(dir.path()).unwrap();
    let after: serde_json::Value =
        serde_json::from_slice(&std::fs::read(dir.path().join("node-identity.json")).unwrap())
            .unwrap();
    assert_eq!(after["nodeId"], before["nodeId"]);
    assert_eq!(after["token"], before["token"]);
    assert_ne!(after["certificatePem"], before["certificatePem"]);
    assert_ne!(after["privateKeyPem"], before["privateKeyPem"]);
    let after_access = AccessInfo::from_state(dir.path()).unwrap();
    assert_eq!(after_access.endpoint, before_access.endpoint);
    assert_eq!(after_access.token, before_access.token);
    assert_ne!(after_access.fingerprint, before_access.fingerprint);

    let current = Identity::load_or_create(dir.path(), None).unwrap();
    assert_eq!(current.node_id(), node_id);
    current
        .publish_access(dir.path(), "https://127.0.0.1:2000")
        .unwrap();
    assert_eq!(
        AccessInfo::from_state(dir.path()).unwrap().fingerprint,
        after_access.fingerprint
    );
}

#[test]
fn plaintext_identity_can_switch_to_tls_without_changing_credentials() {
    let dir = state_dir();
    let plain = Identity::load_or_create_plaintext(dir.path()).unwrap();
    let node_id = plain.node_id().to_owned();
    let stored = std::fs::read_to_string(dir.path().join("node-identity.json")).unwrap();
    assert!(!stored.contains("certificatePem"));
    assert!(!stored.contains("privateKeyPem"));
    assert!(
        plain
            .publish_access(dir.path(), "https://localhost:4941")
            .is_err()
    );
    plain
        .publish_access(dir.path(), "http://localhost:4941")
        .unwrap();
    let access = AccessInfo::from_state(dir.path()).unwrap();
    assert!(access.fingerprint.is_none());
    assert_eq!(plain.log_redactor()(&access.token), "[REDACTED]");
    drop(plain);

    let tls = Identity::load_or_create(dir.path(), None).unwrap();
    assert_eq!(tls.node_id(), node_id);
    assert!(
        tls.publish_access(dir.path(), "http://localhost:4941")
            .is_err()
    );
    tls.publish_access(dir.path(), "https://localhost:4941")
        .unwrap();
    let secure = AccessInfo::from_state(dir.path()).unwrap();
    assert!(secure.token == access.token);
    assert!(secure.fingerprint.is_some());
    drop(tls);

    Identity::load_or_create_plaintext(dir.path())
        .unwrap()
        .publish_access(dir.path(), "http://localhost:4941")
        .unwrap();
    assert!(
        AccessInfo::from_state(dir.path())
            .unwrap()
            .fingerprint
            .is_none()
    );
    Identity::load_or_create(dir.path(), None)
        .unwrap()
        .publish_access(dir.path(), "https://localhost:4941")
        .unwrap();
    assert_eq!(
        AccessInfo::from_state(dir.path()).unwrap().fingerprint,
        secure.fingerprint
    );
}

#[test]
fn configured_certificate_selects_trust_mode_and_checks_key() {
    let dir = state_dir();
    let issued = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
    let other_key = rcgen::KeyPair::generate().unwrap();
    let cert = dir.path().join("cert.pem");
    let key = dir.path().join("key.pem");
    std::fs::write(&cert, issued.cert.pem()).unwrap();
    std::fs::write(&key, other_key.serialize_pem()).unwrap();
    let config = |publish_fingerprint| {
        Some(ConfiguredTls {
            cert_path: cert.clone(),
            key_path: key.clone(),
            publish_fingerprint,
        })
    };
    assert!(matches!(
        Identity::load_or_create(dir.path(), config(true)),
        Err(gsm_node_api::StateError::InvalidIdentity)
    ));
    std::fs::write(&key, issued.signing_key.serialize_pem()).unwrap();
    for pin in [true, false] {
        Identity::load_or_create(dir.path(), config(pin))
            .unwrap()
            .publish_access(dir.path(), "https://localhost:443")
            .unwrap();
        assert_eq!(
            AccessInfo::from_state(dir.path())
                .unwrap()
                .fingerprint
                .is_some(),
            pin
        );
    }
}

#[tokio::test]
async fn tls_and_r1_rpc_distinguish_failures_and_preserve_payload() {
    let dir = state_dir();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let identity = Identity::load_or_create(dir.path(), None).unwrap();
    identity
        .publish_access(dir.path(), &format!("https://{addr}"))
        .unwrap();
    let access = AccessInfo::from_state(dir.path()).unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let (stop, stopped) = oneshot::channel();
    let server = tokio::spawn(serve(
        listener,
        identity,
        TestBackend(calls.clone()),
        async {
            let _ = stopped.await;
        },
    ));
    let mut mismatch = access.clone();
    mismatch.endpoint = format!("http://{addr}");
    assert!(matches!(
        Connection::connect(&mismatch).await,
        Err(ConnectError::FingerprintForPlaintext)
    ));
    mismatch.fingerprint = None;
    // 明文客户端无法在 TLS 监听器上完成真实 RPC，不能切换协议重试。
    let probe = async {
        let connection = Connection::connect(&mismatch).await.ok()?;
        let mut node = proto::node_service_client::NodeServiceClient::new(connection.channel());
        let mut request = Request::new(());
        connection.authorize(&mut request);
        node.get_node_info(request).await.ok()
    };
    assert!(
        timeout(Duration::from_secs(5), probe)
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(calls.load(Ordering::Relaxed), 0);

    let mut wrong_pin = access.clone();
    wrong_pin.fingerprint = Some("0".repeat(64));
    assert!(matches!(
        Connection::connect(&wrong_pin).await,
        Err(ConnectError::CertificateMismatch)
    ));
    let mut untrusted = access.clone();
    untrusted.fingerprint = None;
    assert!(matches!(
        Connection::connect(&untrusted).await,
        Err(ConnectError::Tls)
    ));

    let mut bad_token = access.clone();
    bad_token.token = "wrong-token".into();
    let bad = Connection::connect(&bad_token).await.unwrap();
    let mut node = proto::node_service_client::NodeServiceClient::new(bad.channel());
    let mut req = Request::new(());
    bad.authorize(&mut req);
    assert!(req.metadata().get("authorization").unwrap().is_sensitive());
    assert_eq!(
        node.get_node_info(req).await.unwrap_err().code(),
        Code::Unauthenticated
    );
    assert_eq!(
        node.list_capabilities(()).await.unwrap_err().code(),
        Code::Unauthenticated
    );
    let mut plugin = proto::plugin_service_client::PluginServiceClient::new(bad.channel());
    let mut req = Request::new(proto::InvokeRequest::default());
    bad.authorize(&mut req);
    assert_eq!(
        plugin.invoke(req).await.unwrap_err().code(),
        Code::Unauthenticated
    );
    let mut tasks = proto::task_service_client::TaskServiceClient::new(bad.channel());
    let mut req = Request::new(proto::GetTaskRequest::default());
    bad.authorize(&mut req);
    assert_eq!(
        tasks.get_task(req).await.unwrap_err().code(),
        Code::Unauthenticated
    );
    assert_eq!(
        tasks
            .cancel_task(proto::CancelTaskRequest::default())
            .await
            .unwrap_err()
            .code(),
        Code::Unauthenticated
    );
    let mut bad_terminal =
        proto::terminal_service_client::TerminalServiceClient::new(bad.channel());
    let mut req = Request::new(tokio_stream::empty::<proto::TerminalRequest>());
    bad.authorize(&mut req);
    assert_eq!(
        bad_terminal.attach(req).await.unwrap_err().code(),
        Code::Unauthenticated
    );
    assert_eq!(calls.load(Ordering::Relaxed), 0);

    use proto::plugin_management_service_client::PluginManagementServiceClient;
    let reload = proto::ReloadPluginRequest {
        request_id: "reload-1".into(),
        plugin_id: "demo.plugin".into(),
    };
    let mut management = PluginManagementServiceClient::new(bad.channel());
    assert_eq!(
        management
            .reload_plugin(reload.clone())
            .await
            .unwrap_err()
            .code(),
        Code::Unauthenticated
    );
    let mut req = Request::new(reload.clone());
    bad.authorize(&mut req);
    assert_eq!(
        management.reload_plugin(req).await.unwrap_err().code(),
        Code::Unauthenticated
    );
    let get_config = proto::GetPluginConfigRequest {
        plugin_id: "demo.plugin".into(),
    };
    let save_config = proto::SavePluginConfigRequest {
        request_id: "save-config-1".into(),
        plugin_id: get_config.plugin_id.clone(),
        expected_revision: "config-a".into(),
        json_text: Some(CONFIG_TEXT.into()),
    };
    assert_eq!(
        management
            .get_plugin_config(get_config.clone())
            .await
            .unwrap_err()
            .code(),
        Code::Unauthenticated
    );
    let mut req = Request::new(save_config.clone());
    bad.authorize(&mut req);
    assert_eq!(
        management.save_plugin_config(req).await.unwrap_err().code(),
        Code::Unauthenticated
    );
    assert_eq!(calls.load(Ordering::Relaxed), 0);

    let good = Connection::connect(&access).await.unwrap();
    let mut management = PluginManagementServiceClient::new(good.channel());
    let mut req = Request::new(());
    good.authorize(&mut req);
    let inventory = management.list_plugins(req).await.unwrap().into_inner();
    assert!(inventory.supports_reload && inventory.supports_config_edit);
    assert!(inventory.installed[0].has_editable_config);
    let mut req = Request::new(reload);
    good.authorize(&mut req);
    let reply = management.reload_plugin(req).await.unwrap().into_inner();
    assert!(reply.applied);
    assert_eq!(reply.request_id, "reload-1");
    let installed = reply.installed.unwrap();
    assert!(installed.custom_reload);
    assert_eq!(installed.generation, Some(3));
    let mut req = Request::new(get_config);
    good.authorize(&mut req);
    let config = management
        .get_plugin_config(req)
        .await
        .unwrap()
        .into_inner();
    assert_eq!(config.plugin_id, "demo.plugin");
    assert_eq!(config.revision, "config-a");
    assert_eq!(config.json_text.as_deref(), Some(CONFIG_TEXT));
    assert_eq!(config.mode(), proto::PluginConfigMode::SaveOnly);
    assert!(config.form_available);
    assert_eq!(config.fields[0].key, "limit");
    assert_eq!(config.fields[0].json_value, "9007199254740993");

    let mut req = Request::new(proto::GetPluginConfigRequest {
        plugin_id: "demo.empty".into(),
    });
    good.authorize(&mut req);
    let empty = management
        .get_plugin_config(req)
        .await
        .unwrap()
        .into_inner();
    assert_eq!(empty.json_text.as_deref(), Some(""));
    assert!(!empty.form_available && empty.fields.is_empty());

    let mut req = Request::new(proto::SavePluginConfigRequest {
        expected_revision: "stale".into(),
        ..save_config.clone()
    });
    good.authorize(&mut req);
    let conflict = management.save_plugin_config(req).await.unwrap_err();
    assert_eq!(conflict.code(), Code::FailedPrecondition);
    assert!(!conflict.message().contains("9007199254740993"));

    let mut req = Request::new(save_config);
    good.authorize(&mut req);
    let saved = management
        .save_plugin_config(req)
        .await
        .unwrap()
        .into_inner();
    assert_eq!(saved.outcome(), proto::PluginConfigOutcome::Saved);
    assert_eq!(saved.request_id, "save-config-1");
    assert_eq!(saved.revision.as_deref(), Some("config-b"));
    assert!(saved.installed.unwrap().has_editable_config);
    assert_eq!(calls.load(Ordering::Relaxed), 5);
    drop(management);

    let mut node = proto::node_service_client::NodeServiceClient::new(good.channel());
    let mut req = Request::new(());
    good.authorize(&mut req);
    req.metadata_mut().append(
        "authorization",
        MetadataValue::from_static("Bearer duplicated"),
    );
    assert_eq!(
        node.get_node_info(req).await.unwrap_err().code(),
        Code::Unauthenticated
    );
    let mut req = Request::new(());
    good.authorize(&mut req);
    assert_eq!(
        node.get_node_info(req).await.unwrap().into_inner().node_id,
        "demo-node"
    );
    let mut req = Request::new(());
    good.authorize(&mut req);
    assert!(
        node.list_capabilities(req)
            .await
            .unwrap()
            .into_inner()
            .plugins
            .is_empty()
    );
    let mut plugin = proto::plugin_service_client::PluginServiceClient::new(good.channel());
    let input = prost_types::Struct {
        fields: [(
            "text".into(),
            prost_types::Value {
                kind: Some(prost_types::value::Kind::StringValue(
                    "C:\\Folder with spaces\\\"text\"".into(),
                )),
            },
        )]
        .into(),
    };
    let mut req = Request::new(proto::InvokeRequest {
        request_id: "req-1".into(),
        input: Some(input.clone()),
        ..Default::default()
    });
    good.authorize(&mut req);
    let reply = plugin.invoke(req).await.unwrap().into_inner();
    assert_eq!(reply.request_id, "req-1");
    assert_eq!(reply.output, Some(input));
    assert!(reply.task.is_none());

    use proto::get_task_request::Lookup;
    let mut tasks_good = proto::task_service_client::TaskServiceClient::new(good.channel());
    let mut req = Request::new(proto::GetTaskRequest {
        lookup: Some(Lookup::TaskId("task-1".into())),
    });
    good.authorize(&mut req);
    let task = tasks_good.get_task(req).await.unwrap().into_inner();
    assert_eq!(task.task_id, "task-1");
    assert_eq!(task.state, proto::TaskState::Queued as i32);

    let mut req = Request::new(proto::GetTaskRequest {
        lookup: Some(Lookup::SubmissionKey(proto::TaskSubmissionKey {
            plugin_id: "demo.task".into(),
            action: "run".into(),
            request_id: "req-1".into(),
        })),
    });
    good.authorize(&mut req);
    let task = tasks_good.get_task(req).await.unwrap().into_inner();
    assert_eq!(task.plugin_id, "demo.task");
    assert_eq!(task.action, "run");
    assert_eq!(task.request_id, "req-1");

    let mut req = Request::new(proto::CancelTaskRequest {
        task_id: "task-1".into(),
    });
    good.authorize(&mut req);
    let task = tasks_good.cancel_task(req).await.unwrap().into_inner();
    assert_eq!(task.task_id, "task-1");
    assert_eq!(task.state, proto::TaskState::Cancelled as i32);

    let mut terminal = proto::terminal_service_client::TerminalServiceClient::new(good.channel());
    let mut req = Request::new(tokio_stream::empty::<proto::TerminalRequest>());
    good.authorize(&mut req);
    assert_eq!(
        terminal.attach(req).await.unwrap_err().code(),
        Code::Unimplemented
    );
    drop((terminal, bad_terminal));

    let mut files =
        proto::file_transfer_service_client::FileTransferServiceClient::new(good.channel());
    let mut req = Request::new(proto::TransferQuery::default());
    good.authorize(&mut req);
    assert_eq!(
        files.get_transfer_status(req).await.unwrap_err().code(),
        Code::Unimplemented
    );
    assert_eq!(calls.load(Ordering::Relaxed), 11);
    drop((node, plugin, tasks, tasks_good, files, good, bad));
    stop.send(()).unwrap();
    timeout(Duration::from_secs(5), server)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(matches!(
        Connection::connect(&access).await,
        Err(ConnectError::Transport)
    ));
}

#[tokio::test]
async fn plaintext_rpc_requires_the_same_token_and_rejects_tls() {
    let dir = state_dir();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let identity = Identity::load_or_create_plaintext(dir.path()).unwrap();
    identity
        .publish_access(dir.path(), &format!("http://{addr}"))
        .unwrap();
    let access = AccessInfo::from_state(dir.path()).unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let (stop, stopped) = oneshot::channel();
    let server = tokio::spawn(serve(
        listener,
        identity,
        TestBackend(calls.clone()),
        async {
            let _ = stopped.await;
        },
    ));

    let mut mismatch = access.clone();
    mismatch.endpoint = format!("https://{addr}");
    assert!(matches!(
        Connection::connect(&mismatch).await,
        Err(ConnectError::Tls)
    ));
    let mut bad_token = access.clone();
    bad_token.token = "wrong-token".into();
    let connection = Connection::connect(&bad_token).await.unwrap();
    let mut node = proto::node_service_client::NodeServiceClient::new(connection.channel());
    let mut request = Request::new(());
    connection.authorize(&mut request);
    assert_eq!(
        node.get_node_info(request).await.unwrap_err().code(),
        Code::Unauthenticated
    );
    assert_eq!(calls.load(Ordering::Relaxed), 0);
    drop((node, connection));

    let connection = Connection::connect(&access).await.unwrap();
    let mut node = proto::node_service_client::NodeServiceClient::new(connection.channel());
    let mut request = Request::new(());
    connection.authorize(&mut request);
    assert_eq!(
        node.get_node_info(request)
            .await
            .unwrap()
            .into_inner()
            .node_id,
        "demo-node"
    );
    let mut plugin = proto::plugin_service_client::PluginServiceClient::new(connection.channel());
    let mut request = Request::new(proto::InvokeRequest {
        request_id: "plaintext-call".into(),
        ..Default::default()
    });
    connection.authorize(&mut request);
    assert_eq!(
        plugin
            .invoke(request)
            .await
            .unwrap()
            .into_inner()
            .request_id,
        "plaintext-call"
    );
    assert_eq!(calls.load(Ordering::Relaxed), 2);
    drop((node, plugin, connection));
    stop.send(()).unwrap();
    timeout(Duration::from_secs(5), server)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}
