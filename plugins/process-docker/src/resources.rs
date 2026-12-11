//! 查询与订阅共用只读采样；不更新运行代次，不控制容器生命周期。
use crate::{
    engine::{Engine, EngineError},
    model::{Binding, EngineBinding, Fault, State},
    reconcile::{Service, check_labels, start_time, value},
};
use gsm_plugin_sdk::{
    StreamError, StreamOutput, StreamPeer,
    resource::{ResourceQuery, ResourceSample},
};
use std::time::Duration;
use tokio::{
    sync::watch,
    time::{sleep, timeout},
};
use uuid::Uuid;

pub(crate) const MAX_SAMPLERS: usize = 4;
const CADENCE: Duration = Duration::from_secs(2);
const SAMPLE_BUDGET: Duration = Duration::from_secs(5);

#[derive(Clone, Copy)]
struct RunKey {
    instance: Uuid,
    run: Uuid,
}

impl TryFrom<ResourceQuery> for RunKey {
    type Error = Fault;

    fn try_from(query: ResourceQuery) -> Result<Self, Fault> {
        fn identifier(raw: &str) -> Result<Uuid, Fault> {
            Uuid::parse_str(raw)
                .ok()
                .filter(|id| !id.is_nil())
                .ok_or_else(|| Fault::invalid("Docker 资源请求的实例或运行标识不是有效 UUID"))
        }
        Ok(Self {
            instance: identifier(&query.instance_id)?,
            run: identifier(&query.run_id)?,
        })
    }
}

#[derive(PartialEq, Eq)]
struct ResourceTarget {
    engine: EngineBinding,
    binding: Binding,
    started_at: String,
}

impl Service {
    fn resource_target(&self, key: RunKey) -> Result<ResourceTarget, Fault> {
        // Store 原子替换状态文件，取快照不持生命周期锁；取指标后再核对同一代次。
        let data = self.store.snapshot()?;
        if data.retiring || data.pending_for(key.instance).is_some() {
            return Err(Fault::unavailable(
                "Docker 实例有未完成的生命周期操作，无法绑定资源采样",
            ));
        }
        let entry = data
            .instances
            .get(&key.instance)
            .ok_or_else(|| Fault::missing("Docker 实例不存在"))?;
        let run = entry
            .instance
            .run
            .as_ref()
            .filter(|r| r.run_id == key.run && r.state == State::Running)
            .ok_or_else(|| Fault::missing("Docker 资源目标不再是当前运行代次"))?;
        let binding = entry
            .binding
            .as_ref()
            .filter(|b| {
                !b.resource_unverified && b.container_id.as_deref() == Some(&run.container_id)
            })
            .ok_or_else(|| Fault::unavailable("Docker 资源目标的容器所有权或限额未核实"))?;
        let engine = data
            .engine
            .filter(|e| e.socket_path == self.socket)
            .ok_or_else(|| Fault::unavailable("Docker 资源目标没有与配置一致的 Engine 绑定"))?;
        Ok(ResourceTarget {
            engine,
            binding: binding.clone(),
            started_at: run.started_at.clone(),
        })
    }

    async fn resource_sample(
        &self,
        key: RunKey,
        target: &ResourceTarget,
        engine: &Engine,
    ) -> Result<ResourceSample, Fault> {
        timeout(SAMPLE_BUDGET, async {
            let _permit = self
                .resource_permits
                .acquire()
                .await
                .map_err(Fault::internal)?;
            let id = target
                .binding
                .container_id
                .as_deref()
                .expect("resource binding requires a full ID");
            if target != &self.resource_target(key)? {
                return Err(Fault::missing("Docker 资源目标绑定已改变"));
            }
            // probe 在首次采样固定 API 和 Engine；后续通过 /info 对账，不重协商 API。
            if let Some(result) = engine.pinned_identity() {
                if result != target.engine.id {
                    return Err(Fault::unavailable("资源采样发现 Docker Engine 已改变"));
                }
                engine.check_identity().await.map_err(engine_fault)?;
            } else if engine.probe().await.map_err(engine_fault)?.id != target.engine.id {
                return Err(Fault::unavailable("资源采样发现 Docker Engine 已改变"));
            }
            let inspect = async {
                let observed = engine.inspect(id).await.map_err(engine_fault)?;
                check_labels(self.node, key.instance, &target.binding, &observed)?;
                if !observed.state.running
                    || observed.state.restarting
                    || observed.state.dead
                    || start_time(&observed.state.started_at)?.as_deref()
                        != Some(&target.started_at)
                {
                    return Err(Fault::missing("容器已退出或切换运行代次"));
                }
                Ok(observed.limits)
            };
            let limits = inspect.await?;
            let stats = engine.stats(id).await.map_err(engine_fault)?;
            let after = engine.inspect(id).await.map_err(engine_fault)?;
            engine.check_identity().await.map_err(engine_fault)?;
            check_labels(self.node, key.instance, &target.binding, &after)?;
            if !after.state.running
                || after.state.restarting
                || after.state.dead
                || start_time(&after.state.started_at)?.as_deref() != Some(&target.started_at)
                || target != &self.resource_target(key)?
            {
                return Err(Fault::missing("采样期间容器已退出或切换运行代次"));
            }
            if after.limits != limits {
                return Err(Fault::unavailable(
                    "采样期间 Docker 限额被其他操作者更改，样本未发布",
                ));
            }
            stats
                .sample(&target.started_at, limits.reported())
                .map_err(engine_fault)
        })
        .await
        .map_err(|_| Fault::unavailable("等待 Docker 单次资源采样超时"))?
    }

    pub(crate) async fn resources(&self, query: ResourceQuery) -> Result<serde_json::Value, Fault> {
        let key = RunKey::try_from(query)?;
        let target = self.resource_target(key)?;
        let engine = Engine::new(&target.engine.socket_path).map_err(engine_fault)?;
        let sample = self.resource_sample(key, &target, &engine).await?;
        value(&sample)
    }
}

fn engine_fault(error: EngineError) -> Fault {
    if error.is_not_found() {
        Fault::missing(format!("Docker 资源目标已不存在：{error}"))
    } else {
        Fault::unavailable(format!("Docker 资源采样失败：{error}"))
    }
}

pub(crate) async fn serve(
    service: &Service,
    first: Vec<u8>,
    peer: StreamPeer,
) -> Result<(), StreamError> {
    let query: ResourceQuery = serde_json::from_slice(&first)
        .map_err(|e| Fault::invalid(format!("Docker 资源订阅参数无效：{e}")).into_stream())?;
    let key = RunKey::try_from(query).map_err(Fault::into_stream)?;
    let target = service.resource_target(key).map_err(Fault::into_stream)?;
    let engine =
        Engine::new(&target.engine.socket_path).map_err(|e| engine_fault(e).into_stream())?;
    let (mut input, output) = peer.split();
    let (latest, receiver) = watch::channel(None);
    let sampling = async {
        loop {
            let sample = service
                .resource_sample(key, &target, &engine)
                .await
                .map_err(Fault::into_stream)?;
            latest.send_replace(Some(sample));
            sleep(CADENCE).await;
        }
    };
    tokio::select! {
        biased;
        frame = input.recv() => match frame {
            None => Ok(()),
            Some(_) => Err(Fault::invalid("资源订阅只接受首个查询帧").into_stream()),
        },
        result = sampling => result,
        result = send_latest(output, receiver) => result,
    }
}

async fn send_latest(
    mut output: StreamOutput,
    mut latest: watch::Receiver<Option<ResourceSample>>,
) -> Result<(), StreamError> {
    while latest.changed().await.is_ok() {
        loop {
            let sample = latest.borrow_and_update().clone();
            let Some(sample) = sample else {
                break;
            };
            let payload =
                serde_json::to_vec(&sample).map_err(|e| Fault::internal(e).into_stream())?;
            // 无信用时只保留最新值。SDK 提交前取消不耗信用；已经交付的帧不撤回。
            tokio::select! {
                biased;
                changed = latest.changed() => if changed.is_err() { return Ok(()); },
                result = output.send(payload) => { result?; break; },
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn resource_sampling_does_not_lock_store_and_drops_a_generation_changed_sample() {
        use crate::model::{Entry, Instance, Mode, Run, Settings};
        use gsm_plugin_sdk::StreamCode;
        use serde_json::json;
        use std::{fs, os::unix::fs::PermissionsExt};
        use tokio::{
            io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
            net::UnixListener,
        };

        let root = tempfile::tempdir().unwrap();
        let node = Uuid::new_v4();
        let instance = Uuid::new_v4();
        let run = Uuid::new_v4();
        let nonce = Uuid::new_v4();
        let cid = "a".repeat(64);
        let started = "2026-12-06T00:00:00.000000001Z";
        let node_file = root.path().join("node-identity.json");
        fs::write(&node_file, json!({"nodeId":node}).to_string()).unwrap();
        fs::set_permissions(node_file, fs::Permissions::from_mode(0o600)).unwrap();
        let socket = root.path().join("sample.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let service = Service::new(
            root.path(),
            &Settings {
                socket_path: socket.clone(),
            },
        )
        .unwrap();
        let guard = service.store.lock().unwrap();
        let mut data = guard.read().unwrap();
        data.engine = Some(EngineBinding {
            socket_path: socket,
            id: "resource-engine".into(),
        });
        data.instances.insert(
            instance,
            Entry {
                instance: Instance {
                    instance_id: instance,
                    name: "test".into(),
                    revision: 1,
                    state: State::Running,
                    config: serde_json::from_value(json!({"mode":"docker","image":"test:local"}))
                        .unwrap(),
                    run: Some(Run {
                        run_id: run,
                        mode: Mode::Docker,
                        state: State::Running,
                        container_id: cid.clone(),
                        started_at: started.into(),
                        started_at_ms: None,
                        exited_at_ms: None,
                        exit_code: None,
                        error: None,
                        oom_killed: false,
                    }),
                    error: None,
                },
                binding: Some(Binding {
                    nonce,
                    digest: "fixture-digest".into(),
                    container_id: Some(cid.clone()),
                    resource_unverified: false,
                }),
                history: Default::default(),
                events: Default::default(),
                event_state: Default::default(),
                manual_stop_run_id: None,
                last_handled_crash_run_id: None,
            },
        );
        guard.write(&data).unwrap();
        drop(guard);

        let query = ResourceQuery {
            instance_id: instance.to_string(),
            run_id: run.to_string(),
        };
        let server = async {
            for change in [false, true] {
                let steps = [
                    "/_ping",
                    "/version",
                    "/v1.44/info",
                    "/json",
                    "/stats?stream=false",
                    "/json",
                    "/v1.44/info",
                ];
                let mut inspections = 0;
                for step in steps {
                    let (io, _) = listener.accept().await.unwrap();
                    let mut io = BufReader::new(io);
                    let mut line = String::new();
                    io.read_line(&mut line).await.unwrap();
                    let path = line.split_ascii_whitespace().nth(1).unwrap();
                    assert!(path.ends_with(step), "unexpected request {path}");
                    assert!(line.starts_with("GET "));
                    loop {
                        line.clear();
                        io.read_line(&mut line).await.unwrap();
                        if line == "\r\n" {
                            break;
                        }
                    }
                    let (headers, body) = match step {
                        "/_ping" => ("Api-Version: 1.44\r\n", "OK".into()),
                        "/version" => ("", json!({"Version":"fixture","ApiVersion":"1.44","MinAPIVersion":"1.43","Os":"linux"}).to_string()),
                        "/v1.44/info" => ("", json!({"ID":"resource-engine","OSType":"linux","ServerVersion":"fixture"}).to_string()),
                        "/json" => {
                            inspections += 1;
                            let stamp = if change && inspections == 2 { "2026-12-06T00:00:00.000000002Z" } else { started };
                            ("", json!({"Id":cid,"Image":"fixture",
                              "Config":{"Labels":{"io.gsm.node":node,"io.gsm.instance":instance,"io.gsm.create":nonce,"io.gsm.config":"fixture-digest","io.gsm.provider":"process.docker"},"Tty":true,"OpenStdin":true,"StdinOnce":false},
                              "HostConfig":{"AutoRemove":false,"NanoCpus":250_000_000},
                              "State":{"Status":"running","Running":true,"Restarting":false,"Paused":false,"Dead":false,"OOMKilled":false,"ExitCode":0,"Error":"","StartedAt":stamp,"FinishedAt":"0001-01-01T00:00:00Z"}}).to_string())
                        },
                        "/stats?stream=false" => {
                            assert!(service.store.lock().is_ok(), "stats must not hold the operations lock");
                            ("", json!({"read":"2026-12-06T00:00:02Z","id":cid,"memory_stats":{"usage":1234}}).to_string())
                        },
                        _ => unreachable!(),
                    };
                    io.get_mut().write_all(format!("HTTP/1.1 200 OK\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes()).await.unwrap();
                }
            }
        };
        let client = async {
            let sample = service.resources(query.clone()).await.unwrap();
            assert_eq!(sample["memoryBytes"], "1234");
            assert_eq!(sample["limits"]["cpuMillicores"], 250);
            assert!(sample.get("cpuPercent").is_none());
            assert_eq!(
                service
                    .resources(query)
                    .await
                    .unwrap_err()
                    .into_stream()
                    .code,
                StreamCode::NotFound
            );
        };
        timeout(Duration::from_secs(10), async {
            tokio::join!(server, client);
        })
        .await
        .unwrap();
    }

    #[test]
    fn request_accepts_only_two_nonzero_uuids() {
        let instance = Uuid::new_v4();
        let run = Uuid::new_v4();
        let good = ResourceQuery {
            instance_id: instance.to_string(),
            run_id: run.to_string(),
        };
        let key = RunKey::try_from(good.clone()).unwrap();
        assert_eq!((key.instance, key.run), (instance, run));
        assert!(
            RunKey::try_from(ResourceQuery {
                instance_id: format!("process.docker:{instance}"),
                ..good.clone()
            })
            .is_err()
        );
        assert!(
            RunKey::try_from(ResourceQuery {
                run_id: Uuid::nil().to_string(),
                ..good
            })
            .is_err()
        );
    }
}
