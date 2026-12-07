use std::{path::PathBuf, sync::Arc, time::Duration};

use gsm_node_api::{AccessInfo, ConnectError, Connection};
use gsm_runtime_log::Log;
use serde::Serialize;
use serde_json::Value;
use tokio::sync::{Mutex, RwLock};
use uuid::Uuid;
use zeroize::Zeroizing;

use crate::{
    imports::Imports,
    rpc::{
        BEGIN_PACKAGE_UPLOAD, CAPABILITIES, Frame, GET_PLUGIN_CONFIG, INFO, INVOKE, Methods, Reply,
        SAVE_PLUGIN_CONFIG,
    },
};

pub enum Source {
    State(PathBuf),
    File(PathBuf),
    Entered(AccessInfo),
    Imported(Imports, String),
    Manual(Imports, Uuid),
}

impl Source {
    async fn read(&self) -> Result<AccessInfo, Reply> {
        let read = match self {
            Self::State(path) => {
                let path = path.clone();
                tokio::task::spawn_blocking(move || AccessInfo::from_state(&path).ok())
            }
            Self::File(path) => {
                let path = path.clone();
                tokio::task::spawn_blocking(move || AccessInfo::read(&path).ok())
            }
            Self::Imported(imports, file) => {
                let (imports, file) = (imports.clone(), file.clone());
                tokio::task::spawn_blocking(move || imports.access(&file).ok())
            }
            Self::Manual(imports, id) => {
                let (imports, id) = (imports.clone(), *id);
                tokio::task::spawn_blocking(move || {
                    imports.read_manual(id).ok().map(|node| node.access)
                })
            }
            Self::Entered(access) => return Ok(access.clone()),
        };
        read.await.ok().flatten().ok_or_else(|| {
            Reply::failure(
                "config",
                None,
                "无法读取节点接入信息；请检查文件与权限",
                false,
            )
        })
    }
}

#[derive(Clone)]
pub struct Session(Arc<SessionInner>);

struct SessionInner {
    source: Source,
    methods: Methods,
    log: Log,
    scan: Mutex<()>,
    live: RwLock<Live>,
}

struct Live {
    peer: Option<Arc<Peer>>,
    expected_node: Option<String>,
    boot_id: Option<String>,
    snapshot: Snapshot,
}

pub(crate) struct Peer {
    pub(crate) connection: Connection,
    token: Zeroizing<String>,
    manual_fingerprint: Option<String>,
    file_transfer_http: bool,
    endpoint: String,
}

impl Peer {
    pub(crate) fn redact(&self, reply: &mut Reply) {
        reply.redact(&self.token);
        if let Some(fingerprint) = &self.manual_fingerprint {
            reply.redact_ascii_case(fingerprint);
        }
    }
}

fn redact_config_read(reply: &mut Reply, redact: impl FnOnce(&mut Reply)) {
    let payload = reply
        .response
        .as_mut()
        .and_then(Value::as_object_mut)
        .map(|response| (response.remove("jsonText"), response.remove("fields")));
    redact(reply);
    if let (Some((text, fields)), Some(response)) = (
        payload,
        reply.response.as_mut().and_then(Value::as_object_mut),
    ) {
        response.extend(
            [("jsonText", text), ("fields", fields)]
                .into_iter()
                .filter_map(|(key, value)| value.map(|value| (key.to_owned(), value))),
        );
    }
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Snapshot {
    connected: bool,
    file_transfer_http: bool,
    node: Option<Value>,
    capabilities: Option<Value>,
    problem: Option<Reply>,
    capability_problem: Option<Reply>,
}

impl Snapshot {
    pub fn connected(&self) -> bool {
        self.connected
    }
    pub fn problem(&self) -> Option<&Reply> {
        self.problem.as_ref()
    }
}

impl Session {
    pub async fn expected_node(&self) -> Option<String> {
        self.0.live.read().await.expected_node.clone()
    }
    #[cfg(test)]
    pub fn new(source: Source, log: Log) -> Result<Self, String> {
        Ok(Self::with_methods(source, Methods::new()?, log, None))
    }

    pub fn with_methods(
        source: Source,
        methods: Methods,
        log: Log,
        expected_node: Option<String>,
    ) -> Self {
        Self(Arc::new(SessionInner {
            source,
            methods,
            log,
            scan: Mutex::new(()),
            live: RwLock::new(Live {
                peer: None,
                expected_node,
                boot_id: None,
                snapshot: Snapshot {
                    connected: false,
                    file_transfer_http: false,
                    node: None,
                    capabilities: None,
                    problem: None,
                    capability_problem: None,
                },
            }),
        }))
    }

    pub async fn snapshot(&self) -> Snapshot {
        self.0.live.read().await.snapshot.clone()
    }

    pub async fn probe_loop(&self) {
        loop {
            self.refresh(false, false).await;
            tokio::time::sleep(Duration::from_secs(4)).await;
        }
    }

    pub async fn refresh_with_access(&self, access: AccessInfo) -> Snapshot {
        self.refresh_inner(true, true, Some(access)).await
    }

    pub async fn refresh(&self, force_connect: bool, force_caps: bool) -> Snapshot {
        self.refresh_inner(force_connect, force_caps, None).await
    }

    async fn refresh_inner(
        &self,
        force_connect: bool,
        force_caps: bool,
        access: Option<AccessInfo>,
    ) -> Snapshot {
        let _guard = self.0.scan.lock().await;
        let prior_peer = self.0.live.read().await.peer.clone();
        let ready = if !force_connect {
            if let Some(peer) = prior_peer {
                self.verified(peer).await.ok()
            } else {
                None
            }
        } else {
            None
        };
        let connected = match ready {
            Some(ready) => Ok(ready),
            None => self.connect(access).await,
        };
        let (peer, node, node_id, boot_id) = match connected {
            Ok(ready) => ready,
            Err(reply) => return self.disconnected(reply).await,
        };
        let (have_caps, was_connected, same_boot) = {
            let live = self.0.live.read().await;
            if live
                .expected_node
                .as_ref()
                .is_some_and(|expected| expected != &node_id)
            {
                drop(live);
                return self
                    .disconnected(Reply::failure(
                        "identity",
                        None,
                        "节点标识与先前连接不一致；本进程不会切换到另一节点",
                        false,
                    ))
                    .await;
            }
            (
                live.snapshot.capabilities.is_some(),
                live.snapshot.connected,
                live.boot_id.as_ref() == Some(&boot_id),
            )
        };
        let result = if force_connect || force_caps || !same_boot || !have_caps {
            Some(self.query(&peer, CAPABILITIES).await)
        } else {
            None
        };
        if !was_connected || !same_boot {
            self.0.log.info("节点鉴权成功；已取得节点与启动标识");
        }
        let mut live = self.0.live.write().await;
        live.snapshot.file_transfer_http = peer.file_transfer_http;
        live.peer = Some(peer);
        live.expected_node = Some(node_id);
        live.boot_id = Some(boot_id);
        live.snapshot.connected = true;
        live.snapshot.node = Some(node);
        live.snapshot.problem = None;
        if let Some(reply) = result {
            if reply.code == Some("OK") && reply.response.is_some() {
                live.snapshot.capabilities = reply.response;
                live.snapshot.capability_problem = None;
                self.0.log.debug("已从节点刷新就绪能力");
            } else {
                live.snapshot.capabilities = None;
                live.snapshot.capability_problem = Some(reply);
                self.0.log.warn("查询节点就绪能力失败");
            }
        }
        live.snapshot.clone()
    }

    async fn disconnected(&self, reply: Reply) -> Snapshot {
        let mut live = self.0.live.write().await;
        if live
            .snapshot
            .problem
            .as_ref()
            .map(|old| (old.phase, old.code))
            != Some((reply.phase, reply.code))
        {
            self.0.log.warn(format!(
                "节点未连接：{}{}",
                reply.phase,
                reply
                    .code
                    .map(|code| format!(" ({code})"))
                    .unwrap_or_default()
            ));
        }
        live.peer = None;
        live.snapshot.connected = false;
        live.snapshot.file_transfer_http = false;
        live.snapshot.node = None;
        live.snapshot.capabilities = None;
        live.snapshot.problem = Some(reply);
        live.snapshot.capability_problem = None;
        live.snapshot.clone()
    }

    async fn connect(&self, access: Option<AccessInfo>) -> Result<Verified, Reply> {
        let mut access = match access {
            Some(access) => access,
            None => self.0.source.read().await?,
        };
        let connection =
            match tokio::time::timeout(Duration::from_secs(18), Connection::connect(&access)).await
            {
                Ok(Ok(connection)) => connection,
                Ok(Err(error)) => return Err(connect_error(error)),
                Err(_) => return Err(Reply::failure("transport", None, "连接节点超时", false)),
            };
        let manual_fingerprint = match &self.0.source {
            Source::Manual(..) => access.fingerprint.take(),
            _ => None,
        };
        let file_transfer_http = access.endpoint.starts_with("http://");
        self.verified(Arc::new(Peer {
            connection,
            token: Zeroizing::new(std::mem::take(&mut access.token)),
            manual_fingerprint,
            file_transfer_http,
            endpoint: std::mem::take(&mut access.endpoint),
        }))
        .await
    }

    async fn verified(&self, peer: Arc<Peer>) -> Result<Verified, Reply> {
        let mut reply = self.query_raw(&peer, INFO).await;
        let Some(node) = reply.response.as_ref().filter(|_| reply.code == Some("OK")) else {
            peer.redact(&mut reply);
            return Err(reply);
        };
        let node_id = node["nodeId"]
            .as_str()
            .filter(|id| !id.is_empty())
            .map(str::to_owned);
        let boot_id = node["bootId"]
            .as_str()
            .filter(|id| !id.is_empty())
            .map(str::to_owned);
        if node["apiMajor"].as_u64() != Some(1) || node_id.is_none() || boot_id.is_none() {
            return Err(Reply::failure(
                "identity",
                None,
                "节点标识、启动标识或协议主版本不受支持",
                false,
            ));
        }
        peer.redact(&mut reply);
        let mut node = reply.response.expect("checked");
        if node["apiMinor"].is_null() {
            node["apiMinor"] = Value::from(0);
        }
        Ok((
            peer,
            node,
            node_id.expect("checked"),
            boot_id.expect("checked"),
        ))
    }

    async fn query(&self, peer: &Peer, method: &str) -> Reply {
        let mut reply = self.query_raw(peer, method).await;
        peer.redact(&mut reply);
        reply
    }

    async fn query_raw(&self, peer: &Peer, method: &str) -> Reply {
        match self.0.methods.read_only(method) {
            Ok(request) => request.send(&peer.connection).await,
            Err(reply) => *reply,
        }
    }

    pub(crate) async fn terminal_peer(&self) -> Option<Arc<Peer>> {
        self.0.live.read().await.peer.clone()
    }

    pub(crate) async fn prepare_stream(
        &self,
        frame: Frame,
    ) -> Result<(crate::rpc::Prepared, Arc<Peer>), Reply> {
        let request = self
            .0
            .methods
            .prepare_stream(frame)
            .map_err(|reply| *reply)?;
        let peer = self
            .0
            .live
            .read()
            .await
            .peer
            .clone()
            .ok_or_else(|| Reply::local("节点当前未连接；未发送资源订阅"))?;
        Ok((request, peer))
    }

    pub async fn send(&self, frame: Frame) -> Reply {
        self.send_inner(frame, false).await
    }

    pub async fn send_package_grant(&self, frame: Frame) -> Reply {
        self.send_inner(frame, true).await
    }

    async fn send_inner(&self, frame: Frame, direct: bool) -> Reply {
        let package_grant = frame.method == BEGIN_PACKAGE_UPLOAD;
        let config_read = frame.method == GET_PLUGIN_CONFIG;
        let peer = self.0.live.read().await.peer.clone();
        let method = match frame.method.as_str() {
            INFO => "GetNodeInfo",
            CAPABILITIES => "ListCapabilities",
            INVOKE => "Invoke",
            GET_PLUGIN_CONFIG => "GetPluginConfig",
            SAVE_PLUGIN_CONFIG => "SavePluginConfig",
            _ => "其他方法",
        };
        let mut reply = match (self.0.methods.prepare(frame), &peer) {
            (Err(reply), _) => *reply,
            (Ok(_), None) => Reply::local("节点当前未连接；未发送本次请求"),
            (Ok(request), Some(peer)) => request.send(&peer.connection).await,
        };
        if let Some(peer) = &peer {
            if config_read && reply.code == Some("OK") {
                redact_config_read(&mut reply, |reply| peer.redact(reply));
            } else {
                peer.redact(&mut reply);
            }
            if package_grant {
                crate::package_ticket::constrain(&mut reply, &peer.endpoint, direct);
            }
        } else if reply.phase == "not_sent"
            && reply
                .reason
                .as_ref()
                .is_some_and(|reason| reason.starts_with("Protobuf JSON"))
        {
            reply.reason = Some("Protobuf JSON 无法编码；请检查消息结构和字段类型".to_owned());
        }
        let event = format!(
            "{method}：{}，{} ms",
            reply.code.unwrap_or(reply.phase),
            reply.elapsed_ms
        );
        if reply.code == Some("OK") {
            self.0.log.info(event);
        } else {
            self.0.log.warn(event);
        }
        reply
    }
}

type Verified = (Arc<Peer>, Value, String, String);

#[cfg(test)]
#[test]
fn config_read_keeps_exact_json_and_fields_while_redacting_envelope() {
    use serde_json::json;
    let text = r#"{"auth-token":"fixture-secret", "x":90071992547409931}"#;
    let fields = json!([{"key":"auth-token","jsonValue":"\"fixture-secret\""}]);
    let mut reply = Reply::local("fixture-secret");
    reply.response = Some(json!({"jsonText":text, "fields":fields, "message":"fixture-secret"}));
    redact_config_read(&mut reply, |reply| reply.redact("fixture-secret"));
    assert_eq!(reply.reason.as_deref(), Some("[已隐藏]"));
    let response = reply.response.unwrap();
    assert_eq!(response["jsonText"], text);
    assert_eq!(response["fields"], fields);
    assert_eq!(response["message"], "[已隐藏]");
}

#[cfg(test)]
#[path = "session_tests.rs"]
mod tests;

fn connect_error(error: ConnectError) -> Reply {
    let phase = match error {
        ConnectError::CertificateMismatch => "certificate",
        ConnectError::Tls => "tls",
        ConnectError::Transport => "transport",
        _ => "config",
    };
    Reply::failure(phase, None, error.to_string(), false)
}
