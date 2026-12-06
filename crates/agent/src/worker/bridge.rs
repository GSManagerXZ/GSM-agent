use crate::store::valid_identifier;
use anyhow::{Result, ensure};
use gsm_plugin_sdk::{
    BRIDGE_CREDIT, BridgeCapability, BridgeError, BridgePacket, BridgeSide, HostFrame,
    MAX_BRIDGE_STREAMS, Object, bridge_object_fits,
};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};
use tokio::sync::{mpsc, watch};

const MAX_CAPABILITIES: usize = 32;
const MAX_OPERATIONS: usize = 32;
const MAILBOX: usize = MAX_BRIDGE_STREAMS * (2 * BRIDGE_CREDIT + 3);

pub(super) fn validate_catalog(catalog: &[BridgeCapability], expected: Option<&str>) -> Result<()> {
    ensure!(catalog.len() <= MAX_CAPABILITIES, "桥接能力目录超限");
    let mut keys = BTreeSet::new();
    let mut exported_operations = BTreeSet::new();
    for cap in catalog {
        ensure!(
            expected.is_none_or(|id| id == cap.provider_id)
                && valid_identifier(&cap.provider_id)
                && valid_identifier(&cap.contract)
                && cap.version > 0
                && !cap.operations.is_empty()
                && cap.operations.len() <= MAX_OPERATIONS
                && keys.insert((&cap.provider_id, &cap.contract, cap.version)),
            "无效或重复的桥接能力声明"
        );
        let mut operations = BTreeSet::new();
        ensure!(
            cap.operations.iter().all(|name| valid_identifier(name)
                && operations.insert(name)
                && (expected.is_none() || exported_operations.insert(name))),
            "无效或重复的桥接操作声明；提供方的操作名必须能唯一分派"
        );
    }
    Ok(())
}

#[derive(Clone)]
pub(crate) struct Endpoint(Arc<Peer>);
struct Peer {
    generation: u64,
    mailbox: mpsc::Sender<HostFrame>,
    unusable: watch::Sender<bool>,
    retired: AtomicBool,
}
impl Endpoint {
    pub(super) fn new(generation: u64) -> (Self, mpsc::Receiver<HostFrame>, watch::Receiver<bool>) {
        let (mailbox, rx) = mpsc::channel(MAILBOX);
        let (unusable, stop) = watch::channel(false);
        (
            Self(Arc::new(Peer {
                generation,
                mailbox,
                unusable,
                retired: AtomicBool::new(false),
            })),
            rx,
            stop,
        )
    }
    pub(super) fn active(&self) -> bool {
        !self.0.retired.load(Ordering::Acquire)
            && !*self.0.unusable.borrow()
            && !self.0.mailbox.is_closed()
    }
    pub(super) fn may_deliver(&self, frame: &HostFrame) -> bool {
        self.active()
            || matches!(
                frame,
                HostFrame::BridgePacket {
                    packet: BridgePacket::Close { .. },
                    ..
                }
            )
    }
    fn send(&self, frame: HostFrame) -> bool {
        // 排空期间仍必须答复旧调用的拒绝；其他帧不得派发给退役代次。
        if !self.may_deliver(&frame) || *self.0.unusable.borrow() || self.0.mailbox.is_closed() {
            return false;
        }
        if self.0.mailbox.try_send(frame).is_err() {
            // 关闭不读取的连接并收回其路由；不无限堆积或等待该 Worker。
            self.0.unusable.send_replace(true);
            return false;
        }
        true
    }
    pub(crate) fn reject(&self, stream_id: u64, error: BridgeError) {
        self.send(HostFrame::BridgePacket {
            stream_id,
            side: BridgeSide::Consumer,
            packet: BridgePacket::Close { error: Some(error) },
        });
    }
}

#[derive(Clone, Default)]
pub(crate) struct Hub(Arc<Mutex<Routes>>);
type Key = (u64, BridgeSide, u64);
#[derive(Default)]
struct Routes {
    last_provider_id: u64,
    ids: BTreeMap<Key, u64>,
    streams: BTreeMap<u64, Route>,
    count: BTreeMap<u64, usize>,
}
struct Route {
    peers: [Endpoint; 2],
    ids: [u64; 2],
    outstanding: [usize; 2],
    eof: [bool; 2],
}
const SIDES: [BridgeSide; 2] = [BridgeSide::Consumer, BridgeSide::Provider];
impl Route {
    fn key(&self, end: usize) -> Key {
        (self.peers[end].0.generation, SIDES[end], self.ids[end])
    }
    fn send(&self, end: usize, packet: BridgePacket) -> bool {
        self.peers[end].send(HostFrame::BridgePacket {
            stream_id: self.ids[end],
            side: SIDES[end],
            packet,
        })
    }
}
impl Routes {
    fn insert(&mut self, id: u64, route: Route) {
        for end in 0..2 {
            let key = route.key(end);
            self.ids.insert(key, id);
            *self.count.entry(key.0).or_default() += 1;
        }
        self.streams.insert(id, route);
    }
    fn remove(&mut self, id: u64) -> Option<Route> {
        let route = self.streams.remove(&id)?;
        for end in 0..2 {
            let key = route.key(end);
            self.ids.remove(&key);
            if let Some(count) = self.count.get_mut(&key.0) {
                *count -= 1;
                if *count == 0 {
                    self.count.remove(&key.0);
                }
            }
        }
        Some(route)
    }
}

impl Hub {
    pub(crate) fn open(
        &self,
        from: &Endpoint,
        into: &Endpoint,
        stream_id: u64,
        operation: String,
        params: Object,
    ) -> Result<(), BridgeError> {
        if from.0.generation == into.0.generation || stream_id == 0 || !bridge_object_fits(&params)
        {
            return Err(BridgeError::new(
                "invalidArgument",
                "桥接流不能自路由或参数超限",
            ));
        }
        let mut routes = self.0.lock().unwrap();
        if !from.active() || !into.active() {
            return Err(unavailable());
        }
        if [from, into].iter().any(|peer| {
            routes.count.get(&peer.0.generation).copied().unwrap_or(0) >= MAX_BRIDGE_STREAMS
        }) {
            return Err(BridgeError::new(
                "resourceExhausted",
                "桥接端点流数已达上限",
            ));
        }
        if routes
            .ids
            .contains_key(&(from.0.generation, BridgeSide::Consumer, stream_id))
        {
            return Err(BridgeError::new("invalidArgument", "桥接流 ID 重复"));
        }
        let provider_id = routes
            .last_provider_id
            .checked_add(1)
            .ok_or_else(unavailable)?;
        routes.last_provider_id = provider_id;
        if !into.send(HostFrame::BridgeIncoming {
            stream_id: provider_id,
            operation,
            params,
        }) {
            return Err(unavailable());
        }
        routes.insert(
            provider_id,
            Route {
                peers: [from.clone(), into.clone()],
                ids: [stream_id, provider_id],
                outstanding: [0, 0],
                eof: [false, false],
            },
        );
        Ok(())
    }
    pub(super) fn packet(
        &self,
        from: &Endpoint,
        side: BridgeSide,
        id: u64,
        packet: BridgePacket,
    ) -> Result<()> {
        let mut routes = self.0.lock().unwrap();
        let Some(&route_id) = routes.ids.get(&(from.0.generation, side, id)) else {
            // 已关闭流的在途包无效；不能重新命中下一个流或另一端角色。
            return Ok(());
        };
        let end = usize::from(side == BridgeSide::Provider);
        let other = 1 - end;
        let route = routes.streams.get_mut(&route_id).unwrap();
        let valid = packet.validate().is_ok()
            && match &packet {
                BridgePacket::Data { .. } | BridgePacket::Event { .. } => {
                    !route.eof[end] && route.outstanding[end] < BRIDGE_CREDIT
                }
                BridgePacket::Credit => route.outstanding[other] > 0,
                BridgePacket::Eof => !route.eof[end],
                BridgePacket::Close { .. } => true,
            };
        if !valid {
            let route = routes.remove(route_id).unwrap();
            for peer in 0..2 {
                route.send(
                    peer,
                    BridgePacket::Close {
                        error: Some(BridgeError::new(
                            "protocol_violation",
                            "桥接包越界、信用不足或流已半关闭",
                        )),
                    },
                );
            }
            return Ok(());
        }
        match &packet {
            BridgePacket::Data { .. } | BridgePacket::Event { .. } => route.outstanding[end] += 1,
            BridgePacket::Credit => route.outstanding[other] -= 1,
            BridgePacket::Eof => route.eof[end] = true,
            BridgePacket::Close { .. } => {
                routes.remove(route_id).unwrap().send(other, packet);
                return Ok(());
            }
        }
        if !route.send(other, packet) {
            let route = routes.remove(route_id).unwrap();
            route.send(
                end,
                BridgePacket::Close {
                    error: Some(unknown()),
                },
            );
        }
        Ok(())
    }
    pub(crate) fn retire(&self, endpoint: &Endpoint) {
        let generation = endpoint.0.generation;
        let mut routes = self.0.lock().unwrap();
        endpoint.0.retired.store(true, Ordering::Release);
        let ids = routes
            .ids
            .range(
                (generation, BridgeSide::Consumer, 0)
                    ..=(generation, BridgeSide::Provider, u64::MAX),
            )
            .map(|(_, id)| *id)
            .collect::<Vec<_>>();
        for id in ids {
            if let Some(route) = routes.remove(id) {
                let other = usize::from(route.peers[0].0.generation == generation);
                route.send(
                    other,
                    BridgePacket::Close {
                        error: Some(unknown()),
                    },
                );
                let local = 1 - other;
                if let Err(mpsc::error::TrySendError::Full(_)) =
                    endpoint.0.mailbox.try_send(HostFrame::BridgePacket {
                        stream_id: route.ids[local],
                        side: SIDES[local],
                        packet: BridgePacket::Close {
                            error: Some(unknown()),
                        },
                    })
                {
                    endpoint.0.unusable.send_replace(true);
                }
            }
        }
    }
}
pub(crate) fn unavailable() -> BridgeError {
    BridgeError::new("unavailable", "桥接能力未就绪或没有派发")
}
fn unknown() -> BridgeError {
    BridgeError::new(
        "outcomeUnknown",
        "桥接流已派发，Worker 代次已退出路由；结果未知，不能自动重试",
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bridge_routes_remap_check_side_and_enforce_credit() -> Result<()> {
        let hub = Hub::default();
        let (client, mut client_frames, _) = Endpoint::new(10);
        let (provider, mut frames, _) = Endpoint::new(20);
        let open = |id| hub.open(&client, &provider, id, "echo".into(), Object::new());
        open(42)?;
        let HostFrame::BridgeIncoming {
            stream_id: mapped, ..
        } = frames.try_recv()?
        else {
            panic!("open")
        };
        assert_ne!(mapped, 42);
        hub.packet(&provider, BridgeSide::Consumer, mapped, BridgePacket::Eof)?;
        assert!(client_frames.try_recv().is_err());
        for _ in 0..BRIDGE_CREDIT {
            hub.packet(
                &client,
                BridgeSide::Consumer,
                42,
                BridgePacket::data(vec![1])?,
            )?;
            assert!(
                matches!(frames.try_recv()?, HostFrame::BridgePacket { stream_id, side: BridgeSide::Provider, packet: BridgePacket::Data { .. } } if stream_id == mapped)
            );
        }
        hub.packet(
            &provider,
            BridgeSide::Provider,
            mapped,
            BridgePacket::Credit,
        )?;
        assert!(matches!(
            client_frames.try_recv()?,
            HostFrame::BridgePacket {
                stream_id: 42,
                side: BridgeSide::Consumer,
                packet: BridgePacket::Credit
            }
        ));
        hub.packet(
            &client,
            BridgeSide::Consumer,
            42,
            BridgePacket::data(vec![2])?,
        )?;
        assert!(matches!(
            frames.try_recv()?,
            HostFrame::BridgePacket {
                packet: BridgePacket::Data { .. },
                ..
            }
        ));
        hub.packet(
            &client,
            BridgeSide::Consumer,
            42,
            BridgePacket::data(vec![3])?,
        )?;
        for frame in [frames.try_recv()?, client_frames.try_recv()?] {
            assert!(
                matches!(frame, HostFrame::BridgePacket { packet: BridgePacket::Close { error: Some(error) }, .. } if error.code == "protocol_violation")
            );
        }
        assert!(hub.0.lock().unwrap().streams.is_empty());
        open(43)?;
        assert!(
            matches!(frames.try_recv()?, HostFrame::BridgeIncoming { stream_id, .. } if stream_id > mapped)
        );
        hub.retire(&provider);
        assert!(
            matches!(client_frames.try_recv()?, HostFrame::BridgePacket { stream_id: 43, packet: BridgePacket::Close { error: Some(error) }, .. } if error.code == "outcomeUnknown")
        );
        assert_eq!(open(44).unwrap_err().code, "unavailable");
        Ok(())
    }

    #[test]
    fn retired_worker_still_receives_the_definite_rejection() -> Result<()> {
        let hub = Hub::default();
        let (retired, mut frames, _) = Endpoint::new(10);
        hub.retire(&retired);
        assert!(!retired.active());
        retired.reject(99, unavailable());
        let frame = frames.try_recv()?;
        assert!(retired.may_deliver(&frame));
        assert!(matches!(frame, HostFrame::BridgePacket {
            stream_id: 99, side: BridgeSide::Consumer,
            packet: BridgePacket::Close { error: Some(reason) },
        } if reason.code == "unavailable"));
        Ok(())
    }

    #[test]
    fn bridge_caps_match_package_and_both_endpoint_limits_apply() -> Result<()> {
        let cap = BridgeCapability {
            provider_id: "example.provider".into(),
            contract: "example.contract".into(),
            version: 1,
            operations: vec!["echo".into()],
        };
        assert!(validate_catalog(std::slice::from_ref(&cap), Some("example.other")).is_err());
        let mut next = cap.clone();
        next.version = 2;
        assert!(validate_catalog(&[cap.clone(), next.clone()], Some("example.provider")).is_err());
        next.operations = vec!["echoV2".into()];
        validate_catalog(&[cap, next], Some("example.provider"))?;
        let hub = Hub::default();
        let (a, _a, _) = Endpoint::new(1);
        let (b, _b, _) = Endpoint::new(2);
        let (c, _c, _) = Endpoint::new(3);
        let open = |from, into, id| hub.open(from, into, id, "echo".into(), Object::new());
        assert!(open(&a, &a, 1).is_err());
        for id in 1..=MAX_BRIDGE_STREAMS as u64 {
            open(&a, &b, id)?;
        }
        assert_eq!(open(&c, &b, 1).unwrap_err().code, "resourceExhausted");
        assert_eq!(open(&a, &c, 17).unwrap_err().code, "resourceExhausted");
        hub.retire(&b);
        open(&a, &c, 18)?;
        Ok(())
    }
}
