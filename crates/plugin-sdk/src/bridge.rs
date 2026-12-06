use crate::{Object, WorkerFrame};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, VecDeque},
    fmt,
    future::Future,
    pin::Pin,
    sync::{Arc, Mutex},
};
use tokio::sync::{Notify, mpsc};

pub const BRIDGE_PROTOCOL: u32 = 1;
pub const MAX_BRIDGE_STREAMS: usize = 16;
pub const BRIDGE_CREDIT: usize = 4;
pub const MAX_BRIDGE_DATA: usize = 64 * 1024;

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BridgeCapability {
    pub provider_id: String,
    pub contract: String,
    pub version: u32,
    pub operations: Vec<String>,
}

impl BridgeCapability {
    pub fn matches(&self, provider: &str, contract: &str, version: u32, operation: &str) -> bool {
        self.provider_id == provider
            && self.contract == contract
            && self.version == version
            && self.operations.iter().any(|name| name == operation)
    }
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum BridgeSide {
    Consumer,
    Provider,
}

#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
pub struct BridgeError {
    pub code: String,
    pub message: String,
}
impl BridgeError {
    pub fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
        }
    }
}
impl fmt::Display for BridgeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}
impl std::error::Error for BridgeError {}

#[derive(Debug, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum BridgePacket {
    Data {
        data: String,
    },
    Event {
        value: Object,
    },
    Credit,
    Eof,
    Close {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<BridgeError>,
    },
}

impl BridgePacket {
    pub fn data(data: Vec<u8>) -> Result<Self, BridgeError> {
        if data.is_empty() || data.len() > MAX_BRIDGE_DATA {
            return Err(invalid());
        }
        Ok(Self::Data {
            data: STANDARD.encode(data),
        })
    }
    pub fn validate(&self) -> Result<(), BridgeError> {
        match self {
            Self::Data { data } => {
                decode(data)?;
            }
            Self::Event { value } if !bridge_object_fits(value) => return Err(invalid()),
            Self::Close { error: Some(error) }
                if error.code.is_empty() || error.code.len() > 64 || error.message.len() > 2048 =>
            {
                return Err(invalid());
            }
            _ => (),
        }
        Ok(())
    }
}

pub fn bridge_object_fits(value: &Object) -> bool {
    serde_json::to_vec(value).is_ok_and(|bytes| bytes.len() <= MAX_BRIDGE_DATA)
}
fn decode(data: &str) -> Result<Vec<u8>, BridgeError> {
    if data.is_empty() || data.len() > MAX_BRIDGE_DATA.div_ceil(3) * 4 {
        return Err(invalid());
    }
    let decoded = STANDARD.decode(data).map_err(|_| invalid())?;
    if decoded.len() > MAX_BRIDGE_DATA {
        return Err(invalid());
    }
    Ok(decoded)
}
fn invalid() -> BridgeError {
    BridgeError::new("invalidArgument", "桥接消息格式或大小超出约定")
}
fn unavailable() -> BridgeError {
    BridgeError::new("unavailable", "桥接流已关闭或尚未协商")
}
fn limit() -> BridgeError {
    BridgeError::new("resourceExhausted", "Worker 桥接流已达上限")
}

#[derive(Debug)]
pub enum BridgeMessage {
    Data(Vec<u8>),
    Event(Object),
    Eof,
}

pub(crate) type ProviderHandler = Arc<
    dyn Fn(
            String,
            Object,
            BridgeStream,
        ) -> Pin<Box<dyn Future<Output = Result<(), BridgeError>> + Send>>
        + Send
        + Sync,
>;
pub(crate) struct Extension {
    pub imports: Vec<BridgeCapability>,
    pub exports: Vec<BridgeCapability>,
    pub handler: Option<ProviderHandler>,
}

#[derive(Clone)]
pub struct BridgeClient {
    core: Option<Arc<Core>>,
    scope: Option<Arc<Scope>>,
}
impl fmt::Debug for BridgeClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BridgeClient")
            .field("negotiated", &self.core.is_some())
            .finish()
    }
}

#[derive(Default)]
struct Scope {
    closed: Mutex<Option<Vec<Key>>>,
}
impl Scope {
    fn open() -> Self {
        Self {
            closed: Mutex::new(Some(Vec::new())),
        }
    }
}
pub(crate) struct CallScope(BridgeClient);
impl Drop for CallScope {
    fn drop(&mut self) {
        if let (Some(core), Some(scope)) = (&self.0.core, &self.0.scope) {
            let mut state = core.state.lock().unwrap();
            let keys = scope.closed.lock().unwrap().take().unwrap_or_default();
            for key in keys {
                state.close(key, Some(cancelled()));
            }
            core.output.notify_one();
        }
    }
}

fn cancelled() -> BridgeError {
    BridgeError::new("cancelled", "桥接流持有者已结束")
}
type Key = (BridgeSide, u64);
struct Core {
    state: Mutex<State>,
    output: Notify,
}
#[derive(Default)]
struct State {
    last_id: u64,
    last_provider_id: u64,
    rejections: VecDeque<WorkerFrame>,
    entries: BTreeMap<Key, Entry>,
    stopped: bool,
    last_output: Option<Key>,
}
struct Entry {
    incoming: mpsc::Sender<BridgePacket>,
    outstanding: usize,
    credits: usize,
    ready: Arc<Notify>,
    outbound: VecDeque<WorkerFrame>,
    opening: bool,
    incoming_eof: bool,
    provider_task: Option<tokio::task::AbortHandle>,
    closing: bool,
    scope: Option<Arc<Scope>>,
}
impl State {
    fn insert(
        &mut self,
        key: Key,
        first: Option<WorkerFrame>,
        scope: Option<Arc<Scope>>,
    ) -> mpsc::Receiver<BridgePacket> {
        let (incoming, receiver) = mpsc::channel(BRIDGE_CREDIT + 2);
        self.entries.insert(
            key,
            Entry {
                incoming,
                outstanding: 0,
                credits: BRIDGE_CREDIT,
                ready: Arc::new(Notify::new()),
                opening: first.is_some(),
                outbound: first.into_iter().collect(),
                incoming_eof: false,
                provider_task: None,
                closing: false,
                scope,
            },
        );
        receiver
    }
    fn remove(&mut self, key: Key) {
        if let Some(entry) = self.entries.remove(&key) {
            // 唤醒背压等待者；发送半边不可克隆，最多有一个等待者。
            entry.ready.notify_one();
            if let Some(task) = &entry.provider_task {
                task.abort();
            }
            if let Some(scope) = &entry.scope
                && let Some(keys) = &mut *scope.closed.lock().unwrap()
            {
                keys.retain(|value| *value != key);
            }
        }
    }
    fn close(&mut self, key: Key, error: Option<BridgeError>) {
        let Some(entry) = self.entries.get_mut(&key) else {
            return;
        };
        if entry.closing {
            return;
        }
        if entry.opening {
            self.remove(key);
        } else {
            entry.closing = true;
            entry.ready.notify_one();
            entry
                .outbound
                .push_back(frame(key, BridgePacket::Close { error }));
        }
    }
}
fn frame((side, stream_id): Key, packet: BridgePacket) -> WorkerFrame {
    WorkerFrame::BridgePacket {
        stream_id,
        side,
        packet,
    }
}

impl BridgeClient {
    pub(crate) fn new(enabled: bool) -> Self {
        Self {
            core: enabled.then(|| {
                Arc::new(Core {
                    state: Mutex::new(State::default()),
                    output: Notify::new(),
                })
            }),
            scope: None,
        }
    }
    pub(crate) fn scoped(&self) -> (Self, CallScope) {
        let scoped = Self {
            core: self.core.clone(),
            scope: Some(Arc::new(Scope::open())),
        };
        (scoped.clone(), CallScope(scoped))
    }
    /// 成功表示本地已入队；远端拒绝以终态错误送达，不能据此自动重试。
    pub async fn open(
        &self,
        provider_id: &str,
        contract: &str,
        version: u32,
        operation: &str,
        params: Object,
    ) -> Result<BridgeStream, BridgeError> {
        if !bridge_object_fits(&params)
            || [provider_id, contract, operation]
                .iter()
                .any(|v| v.is_empty() || v.len() > 128)
        {
            return Err(invalid());
        }
        let core = self.core.as_ref().ok_or_else(unavailable)?;
        let mut state = core.state.lock().unwrap();
        if state.stopped {
            return Err(unavailable());
        }
        if state.entries.len() >= MAX_BRIDGE_STREAMS {
            return Err(limit());
        }
        state.last_id = state.last_id.checked_add(1).ok_or_else(limit)?;
        let key = (BridgeSide::Consumer, state.last_id);
        if let Some(scope) = &self.scope {
            scope
                .closed
                .lock()
                .unwrap()
                .as_mut()
                .ok_or_else(unavailable)?
                .push(key);
        }
        let receiver = state.insert(
            key,
            Some(WorkerFrame::BridgeOpen {
                stream_id: key.1,
                provider_id: provider_id.into(),
                contract: contract.into(),
                version,
                operation: operation.into(),
                params,
            }),
            self.scope.clone(),
        );
        core.output.notify_one();
        Ok(BridgeStream::new(core.clone(), key, receiver))
    }
    pub(crate) fn incoming(&self, id: u64) -> anyhow::Result<Option<BridgeStream>> {
        let core = self.core.as_ref().ok_or_else(unavailable)?;
        let mut state = core.state.lock().unwrap();
        anyhow::ensure!(id > state.last_provider_id, "桥接提供端流 ID 重复或回退");
        state.last_provider_id = id;
        let key = (BridgeSide::Provider, id);
        if state.entries.len() >= MAX_BRIDGE_STREAMS {
            // 本地尚未送出的 Open 也占名额；与宿主已投递的 Incoming 可能同时达到上限。
            anyhow::ensure!(
                state.rejections.len() < MAX_BRIDGE_STREAMS,
                "桥接拒绝回执队列超限"
            );
            state.rejections.push_back(frame(
                key,
                BridgePacket::Close {
                    error: Some(limit()),
                },
            ));
            core.output.notify_one();
            return Ok(None);
        }
        let receiver = state.insert(key, None, None);
        Ok(Some(BridgeStream::new(core.clone(), key, receiver)))
    }
    pub(crate) fn provider_task(&self, id: u64, task: tokio::task::AbortHandle) {
        if let Some(core) = &self.core {
            if let Some(entry) = core
                .state
                .lock()
                .unwrap()
                .entries
                .get_mut(&(BridgeSide::Provider, id))
            {
                entry.provider_task = Some(task);
            } else {
                task.abort();
            }
        }
    }
    pub(crate) fn provider_finished(&self, id: u64, error: Option<BridgeError>) {
        if let Some(core) = &self.core {
            let error = if (BridgePacket::Close {
                error: error.clone(),
            })
            .validate()
            .is_ok()
            {
                error
            } else {
                Some(invalid())
            };
            close(core, (BridgeSide::Provider, id), error);
        }
    }
    pub(crate) fn packet(&self, key: Key, packet: BridgePacket) -> anyhow::Result<()> {
        packet.validate()?;
        let core = self.core.as_ref().ok_or_else(unavailable)?;
        let mut state = core.state.lock().unwrap();
        let Some(entry) = state.entries.get_mut(&key) else {
            return Ok(());
        };
        if entry.closing {
            return Ok(());
        }
        match packet {
            BridgePacket::Credit => {
                anyhow::ensure!(entry.credits < BRIDGE_CREDIT, "桥接信用超限");
                entry.credits += 1;
                entry.ready.notify_one();
            }
            BridgePacket::Close { .. } => {
                entry.incoming.try_send(packet)?;
                state.remove(key);
            }
            BridgePacket::Eof => {
                anyhow::ensure!(!entry.incoming_eof, "桥接流重复发送 EOF");
                entry.incoming_eof = true;
                entry.incoming.try_send(packet)?;
            }
            _ => {
                anyhow::ensure!(
                    !entry.incoming_eof && entry.outstanding < BRIDGE_CREDIT,
                    "桥接流数据超出信用或已 EOF"
                );
                entry.outstanding += 1;
                entry.incoming.try_send(packet)?;
            }
        }
        Ok(())
    }
    pub(crate) async fn next_output(&self) -> WorkerFrame {
        let Some(core) = &self.core else {
            return std::future::pending().await;
        };
        loop {
            let wake = core.output.notified();
            {
                let mut state = core.state.lock().unwrap();
                if let Some(rejection) = state.rejections.pop_front() {
                    return rejection;
                }
                let first_open = state
                    .entries
                    .iter()
                    .find_map(|(key, entry)| entry.opening.then_some(*key));
                let eligible = |key: Key, entry: &Entry| {
                    !entry.outbound.is_empty() && (!entry.opening || Some(key) == first_open)
                };
                let key = state
                    .entries
                    .iter()
                    .find_map(|(&key, entry)| {
                        (state.last_output.is_none_or(|last| key > last) && eligible(key, entry))
                            .then_some(key)
                    })
                    .or_else(|| {
                        state
                            .entries
                            .iter()
                            .find_map(|(&key, entry)| eligible(key, entry).then_some(key))
                    });
                if let Some(key) = key {
                    state.last_output = Some(key);
                    let entry = state.entries.get_mut(&key).unwrap();
                    let frame = entry.outbound.pop_front().unwrap();
                    entry.opening = false;
                    if matches!(
                        frame,
                        WorkerFrame::BridgePacket {
                            packet: BridgePacket::Credit,
                            ..
                        }
                    ) {
                        entry.outstanding -= 1;
                    }
                    if matches!(
                        frame,
                        WorkerFrame::BridgePacket {
                            packet: BridgePacket::Close { .. },
                            ..
                        }
                    ) {
                        state.remove(key);
                    }
                    return frame;
                }
            }
            wake.await;
        }
    }
    pub(crate) fn shutdown(&self) {
        if let Some(core) = &self.core {
            let mut state = core.state.lock().unwrap();
            state.stopped = true;
            for key in state.entries.keys().copied().collect::<Vec<_>>() {
                state.remove(key);
            }
        }
    }
}

pub struct BridgeStream {
    sender: BridgeSender,
    receiver: BridgeReceiver,
}
impl BridgeStream {
    fn new(core: Arc<Core>, key: Key, receiver: mpsc::Receiver<BridgePacket>) -> Self {
        Self {
            sender: BridgeSender {
                core: core.clone(),
                key,
                eof: false,
            },
            receiver: BridgeReceiver {
                core,
                key,
                receiver,
                terminal: None,
            },
        }
    }
    pub fn split(self) -> (BridgeSender, BridgeReceiver) {
        (self.sender, self.receiver)
    }
    pub async fn send_data(&mut self, data: Vec<u8>) -> Result<(), BridgeError> {
        self.sender.send_data(data).await
    }
    pub async fn send_event(&mut self, value: Object) -> Result<(), BridgeError> {
        self.sender.send_event(value).await
    }
    pub async fn send_eof(&mut self) -> Result<(), BridgeError> {
        self.sender.send_eof().await
    }
    pub async fn close(&mut self, error: Option<BridgeError>) -> Result<(), BridgeError> {
        self.sender.close(error).await
    }
    pub async fn recv(&mut self) -> Result<Option<BridgeMessage>, BridgeError> {
        self.receiver.recv().await
    }
}

pub struct BridgeSender {
    core: Arc<Core>,
    key: Key,
    eof: bool,
}
impl BridgeSender {
    async fn send(&mut self, packet: BridgePacket) -> Result<(), BridgeError> {
        if self.eof {
            return Err(invalid());
        }
        packet.validate()?;
        loop {
            let notify = {
                let mut state = self.core.state.lock().unwrap();
                let entry = state
                    .entries
                    .get_mut(&self.key)
                    .filter(|entry| !entry.closing)
                    .ok_or_else(unavailable)?;
                let eof = matches!(packet, BridgePacket::Eof);
                if eof || entry.credits > 0 {
                    if !eof {
                        entry.credits -= 1;
                    }
                    self.eof = eof;
                    entry.outbound.push_back(frame(self.key, packet));
                    self.core.output.notify_one();
                    return Ok(());
                }
                entry.ready.clone()
            };
            notify.notified().await;
        }
    }
    pub async fn send_data(&mut self, data: Vec<u8>) -> Result<(), BridgeError> {
        self.send(BridgePacket::data(data)?).await
    }
    pub async fn send_event(&mut self, value: Object) -> Result<(), BridgeError> {
        self.send(BridgePacket::Event { value }).await
    }
    pub async fn send_eof(&mut self) -> Result<(), BridgeError> {
        self.send(BridgePacket::Eof).await
    }
    pub async fn close(&mut self, error: Option<BridgeError>) -> Result<(), BridgeError> {
        let packet = BridgePacket::Close { error };
        packet.validate()?;
        let BridgePacket::Close { error } = packet else {
            unreachable!()
        };
        close(&self.core, self.key, error);
        Ok(())
    }
}
impl Drop for BridgeSender {
    fn drop(&mut self) {
        if !self.eof && self.key.0 == BridgeSide::Consumer {
            close(&self.core, self.key, Some(cancelled()));
        }
    }
}

pub struct BridgeReceiver {
    core: Arc<Core>,
    key: Key,
    receiver: mpsc::Receiver<BridgePacket>,
    terminal: Option<Result<(), BridgeError>>,
}
impl BridgeReceiver {
    pub async fn recv(&mut self) -> Result<Option<BridgeMessage>, BridgeError> {
        if let Some(result) = &self.terminal {
            return result.clone().map(|()| None);
        }
        let msg = match self.receiver.recv().await {
            Some(BridgePacket::Data { data }) => BridgeMessage::Data(decode(&data)?),
            Some(BridgePacket::Event { value }) => BridgeMessage::Event(value),
            Some(BridgePacket::Eof) => return Ok(Some(BridgeMessage::Eof)),
            Some(BridgePacket::Close { error }) => {
                let result = error.map_or(Ok(()), Err);
                self.terminal = Some(result.clone());
                return result.map(|()| None);
            }
            _ => return Err(unavailable()),
        };
        if let Some(entry) = self
            .core
            .state
            .lock()
            .unwrap()
            .entries
            .get_mut(&self.key)
            .filter(|entry| !entry.closing)
        {
            entry
                .outbound
                .push_back(frame(self.key, BridgePacket::Credit));
            self.core.output.notify_one();
        }
        Ok(Some(msg))
    }
}
impl Drop for BridgeReceiver {
    fn drop(&mut self) {
        if self.key.0 == BridgeSide::Consumer {
            close(&self.core, self.key, Some(cancelled()));
        }
    }
}
fn close(core: &Core, key: Key, error: Option<BridgeError>) {
    core.state.lock().unwrap().close(key, error);
    core.output.notify_one();
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tokio::time::{Duration, timeout};

    #[test]
    fn bridge_wire_is_go_compatible_and_data_is_canonical() {
        let packet = BridgePacket::data(vec![0xff, 0x01]).unwrap();
        let value = serde_json::to_value(frame((BridgeSide::Consumer, 7), packet)).unwrap();
        assert_eq!(
            value,
            json!({"type":"bridgePacket","streamId":7,"side":"consumer","packet":{"kind":"data","data":"/wE="}})
        );
        for data in ["", "/wE", "/wF=", "_wE="] {
            assert!(BridgePacket::Data { data: data.into() }.validate().is_err());
        }
        assert!(
            BridgePacket::data(vec![0; MAX_BRIDGE_DATA])
                .unwrap()
                .validate()
                .is_ok()
        );
        assert!(BridgePacket::data(vec![0; MAX_BRIDGE_DATA + 1]).is_err());
    }

    #[tokio::test]
    async fn bridge_credit_backpressure_split_and_terminal_are_distinct() -> anyhow::Result<()> {
        let client = BridgeClient::new(true);
        let stream = client
            .open(
                "fixture.provider",
                "fixture.contract",
                1,
                "echo",
                Object::new(),
            )
            .await?;
        let (mut sender, mut receiver) = stream.split();
        let WorkerFrame::BridgeOpen { stream_id, .. } = client.next_output().await else {
            panic!("expected open")
        };
        let key = (BridgeSide::Consumer, stream_id);
        for _ in 0..BRIDGE_CREDIT {
            sender.send_data(vec![1]).await?;
            assert!(matches!(
                client.next_output().await,
                WorkerFrame::BridgePacket {
                    packet: BridgePacket::Data { .. },
                    ..
                }
            ));
        }
        assert!(
            timeout(Duration::from_millis(10), sender.send_data(vec![2]))
                .await
                .is_err()
        );
        client.packet(key, BridgePacket::Credit)?;
        sender.send_data(vec![3]).await?;
        sender.send_eof().await?;
        drop(sender);
        assert!(matches!(
            client.next_output().await,
            WorkerFrame::BridgePacket {
                packet: BridgePacket::Data { .. },
                ..
            }
        ));
        assert!(matches!(
            client.next_output().await,
            WorkerFrame::BridgePacket {
                packet: BridgePacket::Eof,
                ..
            }
        ));
        assert!(
            timeout(Duration::from_millis(10), receiver.recv())
                .await
                .is_err()
        );
        client.packet(key, BridgePacket::data(vec![4])?)?;
        assert!(
            matches!(receiver.recv().await?, Some(BridgeMessage::Data(data)) if data == vec![4])
        );
        assert!(matches!(
            client.next_output().await,
            WorkerFrame::BridgePacket {
                packet: BridgePacket::Credit,
                ..
            }
        ));
        client.packet(key, BridgePacket::Eof)?;
        assert!(matches!(receiver.recv().await?, Some(BridgeMessage::Eof)));
        client.packet(
            key,
            BridgePacket::Close {
                error: Some(BridgeError::new("outcomeUnknown", "fixture")),
            },
        )?;
        assert_eq!(receiver.recv().await.unwrap_err().code, "outcomeUnknown");
        Ok(())
    }

    #[tokio::test]
    async fn bridge_rejects_only_excess_incoming_when_local_opens_fill_slots() -> anyhow::Result<()>
    {
        let client = BridgeClient::new(true);
        let mut held = Vec::new();
        for _ in 0..MAX_BRIDGE_STREAMS {
            held.push(
                client
                    .open(
                        "fixture.provider",
                        "fixture.contract",
                        1,
                        "echo",
                        Object::new(),
                    )
                    .await?,
            );
        }
        assert!(client.incoming(15)?.is_none());
        assert!(
            matches!(client.next_output().await, WorkerFrame::BridgePacket { stream_id: 15, side: BridgeSide::Provider, packet: BridgePacket::Close { error: Some(error) } } if error.code == "resourceExhausted")
        );
        assert!(matches!(
            client.next_output().await,
            WorkerFrame::BridgeOpen { stream_id: 1, .. }
        ));
        drop(held.pop());
        assert!(client.incoming(16)?.is_some());
        Ok(())
    }

    #[tokio::test]
    async fn dropping_bridge_scope_closes_dispatched_stream_and_rejects_late_open()
    -> anyhow::Result<()> {
        let (client, guard) = BridgeClient::new(true).scoped();
        let _retained = client
            .open(
                "fixture.provider",
                "fixture.contract",
                1,
                "echo",
                Object::new(),
            )
            .await?;
        assert!(matches!(
            client.next_output().await,
            WorkerFrame::BridgeOpen { .. }
        ));
        drop(guard);
        assert!(
            matches!(client.next_output().await, WorkerFrame::BridgePacket { packet: BridgePacket::Close { error: Some(error) }, .. } if error.code == "cancelled")
        );
        assert!(
            client
                .open(
                    "fixture.provider",
                    "fixture.contract",
                    1,
                    "echo",
                    Object::new()
                )
                .await
                .is_err()
        );
        Ok(())
    }
}
