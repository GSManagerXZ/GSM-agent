use super::*;
use std::{
    fs,
    os::unix::fs::PermissionsExt,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering::SeqCst},
    },
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::UnixListener,
    sync::Notify,
    task::{JoinHandle, JoinSet},
    time::timeout,
};

const CID: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const STAMP: &str = "2026-12-06T00:00:00.000000000Z";
const NEXT_STAMP: &str = "2026-12-06T00:00:01.000000000Z";
const TEXT: &str = "save\r停止\r\u{3}";
const TASK: &str = "original-stop";

#[derive(Default)]
struct Mock {
    attaches: AtomicUsize,
    commands: AtomicUsize,
    engine_stops: AtomicUsize,
    kills: AtomicUsize,
    exited: AtomicUsize,
    swap_on_attach: bool,
    drop_attach: bool,
    require_live_input: bool,
    drop_kill_reply: bool,
    hold_kill: bool,
    kill_seen: Notify,
    release_kill: Notify,
    observed: Notify,
    attached: Notify,
    written: Notify,
}

struct Fixture {
    server: JoinHandle<()>,
    mock: Arc<Mock>,
    service: Service,
    target: Target,
    _root: tempfile::TempDir,
}
impl Drop for Fixture {
    fn drop(&mut self) {
        self.server.abort();
    }
}
impl Fixture {
    fn new(mock: Mock, input: &str) -> Self {
        let root = tempfile::tempdir().unwrap();
        let node = Uuid::new_v4();
        let node_file = root.path().join("node-identity.json");
        fs::write(&node_file, json!({"nodeId":node}).to_string()).unwrap();
        fs::set_permissions(&node_file, fs::Permissions::from_mode(0o600)).unwrap();
        let socket = root.path().join("docker.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let service = Service::new(
            root.path(),
            &Settings {
                socket_path: socket.clone(),
            },
        )
        .unwrap();
        let saved = service
            .save(
                serde_json::from_value(
                    json!({"name":"probe","config":{"mode":"docker","image":"fixture"}}),
                )
                .unwrap(),
            )
            .unwrap();
        let id = saved["instanceId"].as_str().unwrap().parse().unwrap();
        let run = Uuid::new_v4();
        let target = Target {
            instance_id: id,
            run_id: Some(run),
            stop_input: input.into(),
        };
        let guard = service.store.lock().unwrap();
        let mut data = guard.read().unwrap();
        data.engine = Some(EngineBinding {
            socket_path: socket,
            id: "fixture".into(),
        });
        let entry = get_mut(&mut data, id).unwrap();
        let binding = Binding {
            nonce: Uuid::new_v4(),
            digest: "config".into(),
            container_id: Some(CID.into()),
            resource_unverified: false,
        };
        let labels = labels(node, id, &binding);
        entry.binding = Some(binding);
        entry.instance.state = State::Running;
        entry.instance.run = Some(serde_json::from_value(json!({
            "runId":run, "mode":"docker", "state":"running", "containerId":CID, "startedAt":STAMP
        })).unwrap());
        data.operations.insert(
            TASK.into(),
            Operation {
                instance_id: id,
                digest: digest(&(Lifecycle::Stop, &target)).unwrap(),
                phase: None,
                result: None,
            },
        );
        guard.write(&data).unwrap();
        let mock = Arc::new(mock);
        let server = tokio::spawn(serve(listener, mock.clone(), labels));
        Self {
            server,
            mock,
            service,
            target,
            _root: root,
        }
    }
    async fn execute(&self) -> Result<Value, Fault> {
        self.execute_kind(Lifecycle::Stop).await
    }
    async fn execute_kind(&self, kind: Lifecycle) -> Result<Value, Fault> {
        let guard = self.service.store.lock()?;
        let mut data = guard.read()?;
        let (engine, _) = self.service.engine(&data).await?;
        let hit = self
            .service
            .refresh(&engine, &guard, &mut data, self.target.instance_id)
            .await?;
        self.service
            .execute(&guard, &mut data, &engine, TASK, kind, &self.target, hit)
            .await
    }
    async fn recover(&self) -> Result<Value, Fault> {
        let guard = self.service.store.lock()?;
        let mut data = guard.read()?;
        let (engine, _) = self.service.engine(&data).await?;
        self.service
            .refresh(&engine, &guard, &mut data, self.target.instance_id)
            .await?;
        operation_result(&data.operations[TASK])
    }
    fn assert_calls(&self, attaches: usize, commands: usize, stops: usize, kills: usize) {
        assert_eq!(
            (
                self.mock.attaches.load(SeqCst),
                self.mock.commands.load(SeqCst),
                self.mock.engine_stops.load(SeqCst),
                self.mock.kills.load(SeqCst)
            ),
            (attaches, commands, stops, kills)
        );
        assert!(!self.server.is_finished());
    }
}

async fn serve(listener: UnixListener, mock: Arc<Mock>, labels: BTreeMap<String, String>) {
    let mut sockets = JoinSet::new();
    loop {
        let io = tokio::select! {
            connection = listener.accept() => connection.unwrap().0,
            Some(result) = sockets.join_next() => { result.unwrap(); continue; }
        };
        let mock = mock.clone();
        let labels = labels.clone();
        sockets.spawn(async move {
            let mut reader = BufReader::new(io);
            let mut line = String::new();
            reader.read_line(&mut line).await.unwrap();
            let Some(path) = line.split_whitespace().nth(1).map(str::to_owned) else { return; };
            while { line.clear(); reader.read_line(&mut line).await.unwrap(); !line.trim().is_empty() } {}
            let (status, header, body) = match path.as_str() {
                "/_ping" => ("200 OK", "API-Version: 1.44\r\n", "OK".into()),
                "/version" => ("200 OK", "", json!({"Version":"fixture","ApiVersion":"1.44","MinAPIVersion":"1.43","Os":"linux"}).to_string()),
                "/v1.44/info" => ("200 OK", "", json!({"ID":"fixture","OSType":"linux","ServerVersion":"fixture"}).to_string()),
                p if p.contains("/containers/json?") => ("200 OK", "", json!([{"Id":CID,"Labels":labels}]).to_string()),
                p if p == format!("/v1.44/containers/{CID}/json") => {
                    let running = mock.exited.load(SeqCst) == 0;
                    let replaced = mock.swap_on_attach && mock.attaches.load(SeqCst) != 0;
                    if mock.commands.load(SeqCst) != 0 { mock.observed.notify_one(); }
                    ("200 OK", "", json!({"Id":CID,"Image":"fixture","Config":{"Labels":labels,"Tty":true,"OpenStdin":true,"StdinOnce":false},"HostConfig":{"AutoRemove":false},"State":{"Status":if running {"running"} else {"exited"},"Running":running,"Restarting":false,"Paused":false,"Dead":false,"OOMKilled":false,"ExitCode":0,"Error":"","StartedAt":if replaced {NEXT_STAMP} else {STAMP},"FinishedAt":if running {"0001-01-01T00:00:00Z"} else {NEXT_STAMP}}}).to_string())
                }
                p if p == format!("/v1.44/containers/{CID}/attach?stream=true&logs=false&stdin=true&stdout=true&stderr=true") => {
                    mock.attaches.fetch_add(1, SeqCst);
                    mock.attached.notify_one();
                    if mock.drop_attach { return; }
                    reader.get_mut().write_all(b"HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\nUpgrade: tcp\r\nContent-Type: application/vnd.docker.raw-stream\r\n\r\n").await.unwrap();
                    if mock.swap_on_attach {
                        assert_eq!(reader.read(&mut [0]).await.unwrap(),0);
                        return;
                    }
                    let expected=if mock.require_live_input {"stop\r"} else {TEXT};
                    let mut input=vec![0;expected.len()];
                    reader.read_exact(&mut input).await.unwrap();
                    assert_eq!(input,expected.as_bytes());
                    if mock.require_live_input {
                        // 模拟 Engine 复制输入前遇到终端输出反压。提前关流或未读输出均不能投递。
                        reader.get_mut().write_all(&vec![b'x';4*1024*1024]).await.unwrap();
                    }
                    mock.commands.fetch_add(1, SeqCst);
                    mock.written.notify_one();
                    if mock.require_live_input {
                        mock.exited.store(1, SeqCst);
                        assert_eq!(reader.read(&mut [0]).await.unwrap(),0);
                    }
                    return;
                }
                p if p == format!("/v1.44/containers/{CID}/stop?t={STOP_SECS}") => {
                    mock.engine_stops.fetch_add(1, SeqCst);
                    mock.exited.store(1, SeqCst);
                    ("204 No Content", "", String::new())
                }
                p if p == format!("/v1.44/containers/{CID}/kill?signal=SIGKILL") => {
                    mock.kills.fetch_add(1, SeqCst);
                    mock.kill_seen.notify_one();
                    if mock.hold_kill { mock.release_kill.notified().await; }
                    mock.exited.store(1, SeqCst);
                    if mock.drop_kill_reply { return; }
                    ("204 No Content", "", String::new())
                }
                _ => panic!("夹具收到意外的 Engine 请求：{path}"),
            };
            let reply = format!("HTTP/1.1 {status}\r\n{header}Content-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
            if let Err(error) = reader.get_mut().write_all(reply.as_bytes()).await {
                // 用户强停会取消正在等回执的只读退出探测。
                assert!(matches!(error.kind(), std::io::ErrorKind::BrokenPipe | std::io::ErrorKind::ConnectionReset), "{error}");
            }
        });
    }
}

#[tokio::test]
async fn direct_kill_persists_intent_before_engine_and_excludes_concurrent_control() {
    let f = Fixture::new(
        Mock {
            hold_kill: true,
            ..Mock::default()
        },
        "",
    );
    let competing = async {
        f.mock.kill_seen.notified().await;
        let snapshot = f.service.store.snapshot().unwrap();
        assert!(
            matches!(snapshot.operations[TASK].phase, Some(Phase::StopUnconfirmed { ref container_id }) if container_id == CID)
        );
        assert_eq!(
            snapshot.instances[&f.target.instance_id].manual_stop_run_id,
            f.target.run_id
        );
        assert!(f.service.store.lock().err().unwrap().is_unavailable());
        assert!(
            f.service
                .stop_control
                .request(f.target.instance_id, f.target.run_id.unwrap())
                .await
                .is_err()
        );
        f.mock.release_kill.notify_one();
    };
    let (answer, ()) = timeout(Duration::from_secs(4), async {
        tokio::join!(f.execute_kind(Lifecycle::Kill), competing)
    })
    .await
    .unwrap();
    let answer = answer.unwrap();
    assert_eq!(answer["stopMode"], "forced");
    assert_eq!(answer["run"]["runId"], json!(f.target.run_id.unwrap()));
    assert_eq!(answer["run"]["state"], "exited");
    assert_eq!(f.recover().await.unwrap(), answer);
    f.assert_calls(0, 0, 0, 1);
}

#[tokio::test]
async fn lost_kill_ack_does_not_become_success_on_worker_replacement() {
    let f = Fixture::new(
        Mock {
            drop_kill_reply: true,
            ..Mock::default()
        },
        "",
    );
    assert!(
        f.execute_kind(Lifecycle::Kill)
            .await
            .unwrap_err()
            .message
            .contains("终止回执不明确")
    );
    let replacement = Service::new(
        f._root.path(),
        &Settings {
            socket_path: f.service.socket.clone(),
        },
    )
    .unwrap();
    let snapshot = replacement.query(Some(f.target.instance_id)).await.unwrap();
    assert_eq!(snapshot["state"], "unknown");
    assert_eq!(
        replacement
            .store
            .snapshot()
            .unwrap()
            .pending_for(f.target.instance_id),
        Some(TASK)
    );
    assert!(f.recover().await.is_err());
    f.assert_calls(0, 0, 0, 1);
}

#[tokio::test]
async fn direct_kill_does_not_target_a_replaced_run() {
    let mut f = Fixture::new(Mock::default(), "");
    let original = f.target.run_id;
    f.target.run_id = Some(Uuid::new_v4());
    assert!(
        f.execute_kind(Lifecycle::Kill)
            .await
            .unwrap_err()
            .message
            .contains("不再是当前代次")
    );
    let snapshot = f.service.store.snapshot().unwrap();
    assert!(snapshot.operations[TASK].phase.is_none());
    assert_eq!(
        snapshot.instances[&f.target.instance_id].manual_stop_run_id,
        None
    );
    assert_eq!(
        snapshot.instances[&f.target.instance_id]
            .instance
            .run
            .as_ref()
            .map(|run| run.run_id),
        original
    );
    f.assert_calls(0, 0, 0, 0);
}

#[tokio::test]
async fn command_keeps_original_attach_during_output_backpressure_and_writes_stop_cr_once() {
    let f = Fixture::new(
        Mock {
            require_live_input: true,
            ..Mock::default()
        },
        "stop\r",
    );
    let reply = timeout(Duration::from_secs(5), f.execute())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(reply["stopMode"], "exited");
    assert_eq!(f.recover().await.unwrap(), reply);
    f.assert_calls(1, 1, 0, 0);
}

#[tokio::test]
async fn command_writes_once_with_persisted_intent_and_waits_for_real_exit() {
    let f = Fixture::new(Mock::default(), TEXT);
    let control = async {
        f.mock.written.notified().await;
        assert!(matches!(
            f.service.store.snapshot().unwrap().operations[TASK].phase,
            Some(Phase::Stopping {
                command: Some(_),
                ..
            })
        ));
        let snapshot = f.service.query(Some(f.target.instance_id)).await.unwrap();
        assert_eq!(snapshot["state"], "stopping");
        f.mock.observed.notified().await;
        f.mock.exited.store(1, SeqCst);
    };
    let (reply, ()) = timeout(Duration::from_secs(4), async {
        tokio::join!(f.execute(), control)
    })
    .await
    .unwrap();
    let reply = reply.unwrap();
    assert_eq!(reply["run"]["runId"], json!(f.target.run_id));
    assert_eq!(reply["run"]["state"], "exited");
    assert_eq!(reply["stopMode"], "exited");
    assert_eq!(f.recover().await.unwrap(), reply);
    f.assert_calls(1, 1, 0, 0);
}

#[tokio::test]
async fn worker_interruption_or_lost_attach_reply_only_observes_original_run() {
    let f = Fixture::new(Mock::default(), TEXT);
    {
        let run = f.execute();
        tokio::pin!(run);
        tokio::select! {
            _ = f.mock.written.notified() => (),
            result = &mut run => panic!("在等待退出前返回：{result:?}"),
            _ = tokio::time::sleep(Duration::from_secs(4)) => panic!("没收到模拟输入"),
        }
        // 离开作用域丢弃仍持锁的 future，模拟 Worker 中断。
    }
    assert!(
        f.recover()
            .await
            .unwrap_err()
            .message
            .contains("没有重新派发")
    );
    f.mock.exited.store(1, SeqCst);
    assert_eq!(f.recover().await.unwrap()["stopMode"], "exited");
    f.assert_calls(1, 1, 0, 0);

    let f = Fixture::new(
        Mock {
            drop_attach: true,
            ..Mock::default()
        },
        TEXT,
    );
    let exit = async {
        f.mock.attached.notified().await;
        f.mock.exited.store(1, SeqCst);
    };
    let (reply, ()) = timeout(Duration::from_secs(4), async {
        tokio::join!(f.execute(), exit)
    })
    .await
    .unwrap();
    assert_eq!(reply.unwrap()["stopMode"], "exited");
    f.assert_calls(1, 0, 0, 0);
}

#[tokio::test]
async fn replacement_after_attach_receives_no_command_and_legacy_stop_still_uses_engine() {
    let f = Fixture::new(
        Mock {
            swap_on_attach: true,
            ..Mock::default()
        },
        TEXT,
    );
    let result = timeout(Duration::from_secs(4), f.execute()).await.unwrap();
    assert!(result.unwrap_err().message.contains("原运行代次退出"));
    f.assert_calls(1, 0, 0, 0);
    let f = Fixture::new(Mock::default(), "");
    assert_eq!(
        timeout(Duration::from_secs(4), f.execute())
            .await
            .unwrap()
            .unwrap()["stopMode"],
        "exited"
    );
    f.assert_calls(0, 0, 1, 0);
}

#[tokio::test]
async fn timeout_is_persistent_failure_without_automatic_engine_control() {
    let f = Fixture::new(Mock::default(), TEXT);
    let failure = timeout(Duration::from_secs(35), f.execute())
        .await
        .unwrap()
        .unwrap_err();
    assert!(failure.is_unavailable() && failure.message.contains("退出超时"));
    let data = f.service.store.snapshot().unwrap();
    assert!(data.pending_for(f.target.instance_id).is_none());
    f.mock.exited.store(1, SeqCst);
    assert_eq!(f.recover().await.unwrap_err().message, failure.message);
    f.assert_calls(1, 1, 0, 0);
}

#[tokio::test]
async fn explicit_force_only_targets_original_run_and_lost_kill_keeps_protection() {
    for lost in [false, true] {
        let f = Fixture::new(
            Mock {
                drop_kill_reply: lost,
                ..Mock::default()
            },
            TEXT,
        );
        let force = async {
            f.mock.written.notified().await;
            assert!(
                f.service
                    .stop_control
                    .request(f.target.instance_id, Uuid::new_v4())
                    .await
                    .is_err()
            );
            f.service
                .stop_control
                .request(f.target.instance_id, f.target.run_id.unwrap())
                .await
        };
        let (reply, forced) = timeout(Duration::from_secs(4), async {
            tokio::join!(f.execute(), force)
        })
        .await
        .unwrap();
        if lost {
            assert!(reply.unwrap_err().message.contains("强停回执不明确"));
            assert!(forced.is_err());
            assert!(f.recover().await.is_err());
            assert!(matches!(
                f.service.store.snapshot().unwrap().operations[TASK].phase,
                Some(Phase::StopUnconfirmed { .. })
            ));
        } else {
            assert_eq!(reply.unwrap()["stopMode"], "forced");
            assert!(forced.is_ok());
        }
        f.assert_calls(1, 1, 0, 1);
    }
}

#[test]
fn old_stop_digest_and_phase_wire_shape_are_unchanged() {
    let id = Uuid::from_u128(1);
    let run = Uuid::from_u128(2);
    let legacy = format!(r#"["Stop",{{"instanceId":"{id}","runId":"{run}"}}]"#);
    let mut target = Target {
        instance_id: id,
        run_id: Some(run),
        stop_input: String::new(),
    };
    let old_digest = hex::encode(Sha256::digest(legacy.as_bytes()));
    assert_eq!(digest(&(Lifecycle::Stop, &target)).unwrap(), old_digest);
    target.stop_input = TEXT.into();
    assert_ne!(digest(&(Lifecycle::Stop, &target)).unwrap(), old_digest);
    let legacy = json!({"Stopping":{"started_at":STAMP}});
    let phase: Phase = serde_json::from_value(legacy.clone()).unwrap();
    assert!(matches!(phase, Phase::Stopping { command: None, .. }));
    assert_eq!(serde_json::to_value(phase).unwrap(), legacy);

    #[derive(serde::Deserialize)]
    enum OldPhase {
        Stopping { started_at: String },
    }
    let current = Phase::Stopping {
        started_at: STAMP.into(),
        command: Some(CommandStop {
            container_id: CID.into(),
            run_id: run,
            deadline_ms: 0,
            forced: false,
        }),
        kill_run_id: None,
    };
    let OldPhase::Stopping { started_at } =
        serde_json::from_value(serde_json::to_value(current).unwrap()).unwrap();
    assert_eq!(started_at, STAMP);
}

#[tokio::test]
async fn recovery_expires_command_intent_but_reads_legacy_stopping_normally() {
    let f = Fixture::new(Mock::default(), TEXT);
    let guard = f.service.store.lock().unwrap();
    let mut data = guard.read().unwrap();
    phase(
        &guard,
        &mut data,
        TASK,
        Some(Phase::Stopping {
            started_at: STAMP.into(),
            command: Some(CommandStop {
                container_id: CID.into(),
                run_id: f.target.run_id.unwrap(),
                deadline_ms: 0,
                forced: false,
            }),
            kill_run_id: None,
        }),
    )
    .unwrap();
    drop(guard);
    assert!(f.recover().await.unwrap_err().message.contains("退出超时"));
    assert!(
        f.service.store.snapshot().unwrap().operations[TASK]
            .phase
            .is_none()
    );
    f.assert_calls(0, 0, 0, 0);

    let f = Fixture::new(Mock::default(), "");
    let guard = f.service.store.lock().unwrap();
    let mut data = guard.read().unwrap();
    data.operations.get_mut(TASK).unwrap().phase =
        Some(serde_json::from_value(json!({"Stopping":{"started_at":STAMP}})).unwrap());
    guard.write(&data).unwrap();
    drop(guard);
    assert!(
        f.recover()
            .await
            .unwrap_err()
            .message
            .contains("没有重新派发")
    );
    f.mock.exited.store(1, SeqCst);
    assert!(
        f.recover()
            .await
            .unwrap_err()
            .message
            .contains("不能确认由原请求停止")
    );
    assert!(
        f.service.store.snapshot().unwrap().operations[TASK]
            .phase
            .is_none()
    );
    f.assert_calls(0, 0, 0, 0);
}
