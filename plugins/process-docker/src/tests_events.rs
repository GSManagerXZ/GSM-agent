use super::*;
use crate::reconcile::digest;use std::{
    fs,
    os::unix::fs::PermissionsExt,
    sync::Mutex,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::UnixListener,
    time::{Duration, sleep},
};

#[derive(Default)]
struct EngineState {
    mounts: Option<serde_json::Value>,
    // 空字符串表示沿用默认的完整镜像 ID；用例可改成其他 ID 或无效值。
    image: String,
    // 原容器声明的运行用户与它所用镜像的元数据；空值即 root、amd64、无 VOLUME。
    container_user: String,
    image_user: String,
    architecture: String,
    volumes: serde_json::Value,
    running: bool,
    exit_code: i32,
    oom: bool,
    started_at: String,
    finished_at: String,
    starts: usize,
}

struct Fixture {
    service: std::sync::Arc<Service>,
    id: Uuid,
    binding: crate::model::Binding,
    state: std::sync::Arc<Mutex<EngineState>>,
    server: tokio::task::JoinHandle<()>,
    #[allow(dead_code)]
    root: tempfile::TempDir,
}

fn stamp(time: chrono::DateTime<chrono::Utc>) -> String {
    time.to_rfc3339_opts(chrono::SecondsFormat::Nanos, true)
}

/// 夹具默认的完整镜像 ID；空字符串表示沿用它。
fn fixture_image(image: &str) -> String {
    if image.is_empty() {
        format!("sha256:{}", "a".repeat(64))
    } else {
        image.to_owned()
    }
}

async fn fixture(image: &str) -> Fixture {
    let root = tempfile::tempdir().unwrap();
    let mut cfg = serde_json::json!({"mode":"docker","image":image});
    if image == crate::steam_helper::minecraft::IMAGE {
        let game = root.path().join("game");
        fs::create_dir(&game).unwrap();
        cfg["mounts"] = serde_json::json!([{"target":"/data","source":game,"readOnly":false}]);
        cfg["args"] = serde_json::json!(["java21","-jar","server.jar"]);
        cfg["workingDir"] = serde_json::json!("/data");
    }
    configured(root, cfg).await
}

/// 没有本节点部署记录的手工实例：任意镜像和启动参数，/data 绑定到夹具内的 game 目录。
async fn standalone_fixture(extra_mounts: serde_json::Value) -> Fixture {
    let root = tempfile::tempdir().unwrap();
    let game = root.path().join("game");
    fs::create_dir(&game).unwrap();
    let mut cfg = serde_json::json!({"mode":"docker","image":"ghcr.io/example/purpur:latest",
        "args":["java","-jar","purpur.jar"],"workingDir":"/data",
        "mounts":[{"target":"/data","source":game,"readOnly":false}]});
    cfg["mounts"]
        .as_array_mut()
        .unwrap()
        .extend(extra_mounts.as_array().cloned().unwrap_or_default());
    configured(root, cfg).await
}

async fn configured(root: tempfile::TempDir, cfg: serde_json::Value) -> Fixture {
    let node = Uuid::new_v4();
    let node_file = root.path().join("node-identity.json");
    fs::write(&node_file, serde_json::json!({"nodeId": node}).to_string()).unwrap();
    fs::set_permissions(&node_file, fs::Permissions::from_mode(0o600)).unwrap();
    let socket = root.path().join("test.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let service = std::sync::Arc::new(
        Service::new(
            root.path(),
            &crate::model::Settings {
                socket_path: socket.clone(),
            },
        )
        .unwrap(),
    );
    let config: crate::model::Config = serde_json::from_value(cfg).unwrap();
    let id = Uuid::new_v4();
    let cid = "d".repeat(64);
    let binding = crate::model::Binding {
        nonce: Uuid::new_v4(),
        digest: digest(&config).unwrap(),
        container_id: Some(cid.clone()),
        resource_unverified: false,
    };
    let labels = crate::reconcile::labels(node, id, &binding);
    let mut data = crate::model::Data::default();
    data.engine = Some(crate::model::EngineBinding {
        socket_path: socket.clone(),
        id: "events-engine".into(),
    });
    data.instances.insert(
        id,
        crate::model::Entry {
            instance: crate::model::Instance {
                instance_id: id,
                name: "probe".into(),
                revision: 1,
                state: crate::model::State::Exited,
                config,
                run: None,
                error: None,
            },
            binding: Some(binding.clone()),
            history: Default::default(),
            events: Default::default(),
            event_state: Default::default(),
            manual_stop_run_id: None,
            last_handled_crash_run_id: None,
        },
    );
    {
        let guard = service.store.lock().unwrap();
        guard.write(&data).unwrap();
    }
    let state = std::sync::Arc::new(Mutex::new(EngineState::default()));
    let server_state = state.clone();
    let server = tokio::spawn(async move {
        loop {
            let (io, _) = listener.accept().await.unwrap();
            let mut reader = BufReader::new(io);
            let mut line = String::new();
            reader.read_line(&mut line).await.unwrap();
            let path = line.split_whitespace().nth(1).unwrap().to_owned();
            let mut length = 0;
            loop {
                line.clear();
                reader.read_line(&mut line).await.unwrap();
                if line.trim().is_empty() {
                    break;
                }
                if let Some((key, len)) = line.split_once(':')
                    && key.eq_ignore_ascii_case("content-length")
                {
                    length = len.trim().parse::<usize>().unwrap();
                }
            }
            if length > 0 {
                reader.read_exact(&mut vec![0; length]).await.unwrap();
            }
            let (status, api, body) = {
                let mut state = server_state.lock().unwrap();
                match path.as_str() {
                    "/_ping" => ("200 OK", "API-Version: 1.44\r\n", "OK".into()),
                    "/version" => (
                        "200 OK",
                        "",
                        serde_json::json!({"Version":"fixture","ApiVersion":"1.44","MinAPIVersion":"1.43","Os":"linux"}).to_string(),
                    ),
                    "/v1.44/info" => (
                        "200 OK",
                        "",
                        serde_json::json!({"ID":"events-engine","OSType":"linux","ServerVersion":"fixture"}).to_string(),
                    ),
                    p if p.contains("/containers/json?") => {
                        let matches = p.contains(&labels.get(crate::reconcile::NONCE).map(String::as_str).unwrap_or_default());
                        let list = if matches {
                            serde_json::json!([{"Id":cid,"Labels":labels}])
                        } else {
                            serde_json::json!([])
                        };
                        ("200 OK", "", list.to_string())
                    }
                    p if p.starts_with("/v1.44/images/") && p.ends_with("/json") => {
                        let body = serde_json::json!({"Id":fixture_image(&state.image),"Os":"linux",
                            "Architecture":if state.architecture.is_empty() { "amd64".to_owned() } else { state.architecture.clone() },
                            "Config":{"User":state.image_user,"Volumes":if state.volumes.is_null() { serde_json::json!({}) } else { state.volumes.clone() }}});
                        ("200 OK", "", body.to_string())
                    }
                    p if p.contains("/attach?") => ("503 Service Unavailable", "", "{}".into()),
                    p if p.ends_with("/start") => {
                        state.starts += 1;
                        state.running = true;
                        state.started_at = stamp(chrono::Utc::now());
                        ("204 No Content", "", String::new())
                    }
                    p if p == format!("/v1.44/containers/{cid}/json") => {
                        let body = serde_json::json!({
                            "Id":cid,"Image":fixture_image(&state.image),
                            "Mounts":state.mounts,
                            "Config":{"Labels":labels,"Tty":true,"OpenStdin":true,"StdinOnce":false,"User":state.container_user},
                            "HostConfig":{"AutoRemove":false,"NetworkMode":"default"},
                            "State":{
                                "Status":if state.running {"running"} else {"exited"},
                                "Running":state.running,"Restarting":false,"Paused":false,"Dead":false,
                                "OOMKilled":state.oom,"ExitCode":state.exit_code,"Error":"",
                                "StartedAt":if state.running || state.started_at.is_empty() { state.started_at.clone() } else { state.started_at.clone() },
                                "FinishedAt":if state.running { "0001-01-01T00:00:00Z".to_string() } else { state.finished_at.clone() },
                            }
                        });
                        ("200 OK", "", body.to_string())
                    }
                    _ => panic!("unexpected mock HTTP path {path}"),
                }
            };
            let wire = format!(
                "HTTP/1.1 {status}\r\n{api}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            reader.get_mut().write_all(wire.as_bytes()).await.unwrap();
        }
    });
    Fixture {
        service,
        id,
        binding,
        state,
        server,
        root,
    }
}

impl Fixture {
    fn cid(&self) -> String {
        self.binding.container_id.clone().unwrap()
    }

    fn set_exited(&self, exit_code: i32, oom: bool) {
        let now = chrono::Utc::now();
        let mut state = self.state.lock().unwrap();
        state.running = false;
        state.exit_code = exit_code;
        state.oom = oom;
        state.started_at = stamp(now - chrono::Duration::seconds(2));
        state.finished_at = stamp(now);
    }

    fn starts(&self) -> usize {
        self.state.lock().unwrap().starts
    }

    fn events_get(&self) -> serde_json::Value {
        self.service.events_get(self.id).unwrap()
    }

    fn entry_snapshot(&self) -> crate::model::Entry {
        let guard = self.service.store.lock().unwrap();
        guard.read().unwrap().instances[&self.id].clone()
    }

    fn persist_event_state(&self, update: impl FnOnce(&mut crate::events::EventRuntimeState)) {
        let guard = self.service.store.lock().unwrap();
        let mut data = guard.read().unwrap();
        let entry = data.instances.get_mut(&self.id).unwrap();
        update(&mut entry.event_state);
        guard.write(&data).unwrap();
    }

    async fn until(&self, what: &str, cond: impl Fn() -> bool) {
        for _ in 0..160 {
            if cond() {
                return;
            }
            sleep(Duration::from_millis(50)).await;
        }
        panic!("等待超时：{what}");
    }
}

#[tokio::test]
async fn minecraft_checks_engine_and_actual_data_mount_before_maintenance() {
    use crate::reconcile::WriterIdentity;
    use gsm_steam_maintenance::{Lease,Scope,Store,protocol::{CheckRequest,MinecraftCheck}};
    use serde_json::json;
    let f=fixture(crate::steam_helper::minecraft::IMAGE).await;
    f.set_exited(0,false);
    let game=f.root.path().join("game");
    let task=Uuid::new_v4();
    let scope=Scope::capture(&game).unwrap();
    let leases=Store::new(f.root.path());
    leases.lock().unwrap().claim(Lease{task,instance:Some(f.id),scope:scope.clone()}).unwrap();
    let mut req=CheckRequest{task_id:task,instance_id:Some(f.id),revision:Some("1".into()),minecraft:Some(MinecraftCheck{mode:"docker".into(),program:Some("java21".into()),args:Some(vec!["-jar".into(),"server.jar".into()]),environment_id:None,engine_id:Some("events-engine".into()),folder:None})};
    let valid=json!({"Type":"bind","Source":game,"Destination":"/data","RW":true});
    for mounts in [json!([]),json!([{"Type":"bind","Source":game,"Destination":"/data","RW":false}]),json!([{"Type":"bind","Source":f.root.path(),"Destination":"/data","RW":true}]),json!([valid,{"Type":"volume","Destination":"/data/mods"}])] {
        f.state.lock().unwrap().mounts=Some(mounts);
        assert!(f.service.steam_check(req.clone()).await.is_err());
    }
    f.state.lock().unwrap().mounts=Some(json!([valid.clone()]));
    f.service.steam_check(req.clone()).await.unwrap();
    let image=fixture_image("");
    let writer=WriterIdentity{image:&image,user:"0:0"};
    f.service.check_mounts(req.clone(),Some(writer)).await.unwrap();
    let other=format!("sha256:{}","b".repeat(64));
    assert!(f.service.check_mounts(req.clone(),Some(WriterIdentity{image:&other,user:"0:0"})).await.is_err());
    let mut wrong_revision=req.clone();
    wrong_revision.revision=Some("2".into());
    assert!(f.service.check_mounts(wrong_revision,Some(writer)).await.is_err());
    // 带部署记录的发布身份来自部署流程，不按原容器运行用户拦截；助手镜像的 ABI 与 VOLUME 声明仍然核对。
    f.state.lock().unwrap().container_user="1000:1000".into();
    f.service.check_mounts(req.clone(),Some(writer)).await.unwrap();
    f.state.lock().unwrap().container_user=String::new();
    f.state.lock().unwrap().architecture="arm64".into();
    let abi=f.service.check_mounts(req.clone(),Some(writer)).await.unwrap_err();
    assert!(abi.message.contains("amd64"),"{abi}");
    f.state.lock().unwrap().architecture=String::new();
    f.state.lock().unwrap().volumes=json!({"/data/mods":{}});
    assert!(f.service.check_mounts(req.clone(),Some(writer)).await.is_err());
    f.state.lock().unwrap().volumes=json!({"/data":{}});
    f.service.check_mounts(req.clone(),Some(writer)).await.unwrap();
    f.state.lock().unwrap().volumes=serde_json::Value::Null;
    assert!(f.service.start_internal(f.id,true).await.is_err());
    assert_eq!(f.starts(),0);
    req.minecraft.as_mut().unwrap().engine_id=Some("other".into());
    assert!(f.service.steam_check(req.clone()).await.is_err());
    leases.lock().unwrap().release(task,&scope).unwrap();
    req.minecraft.as_mut().unwrap().engine_id=Some("events-engine".into());
    assert!(f.service.check_mounts(req,Some(writer)).await.is_err());
    f.server.abort();
}

#[tokio::test]
async fn standalone_minecraft_writer_check_follows_the_instance_container_without_a_record() {
    use crate::reconcile::WriterIdentity;
    use gsm_steam_maintenance::{Lease,Scope,Store,protocol::{CheckRequest,MinecraftCheck}};
    use serde_json::json;
    let f=standalone_fixture(json!([])).await;
    f.set_exited(0,false);
    let game=f.root.path().join("game");
    let task=Uuid::new_v4();
    let scope=Scope::capture(&game).unwrap();
    let leases=Store::new(f.root.path());
    leases.lock().unwrap().claim(Lease{task,instance:Some(f.id),scope:scope.clone()}).unwrap();
    let req=CheckRequest{task_id:task,instance_id:Some(f.id),revision:Some("1".into()),minecraft:Some(MinecraftCheck::mode_only("docker","mods"))};
    let valid=json!({"Type":"bind","Source":game,"Destination":"/data","RW":true});
    // 原容器缺失、/data 不可写、指向别处或仍在运行时，不能以目录所属身份发布。
    for mounts in [json!([]),json!([{"Type":"bind","Source":game,"Destination":"/data","RW":false}]),json!([{"Type":"bind","Source":f.root.path(),"Destination":"/data","RW":true}]),json!([valid.clone(),{"Type":"bind","Source":game,"Destination":"/data","RW":false}])] {
        f.state.lock().unwrap().mounts=Some(mounts);
        assert!(f.service.steam_check(req.clone()).await.is_err());
    }
    let image=fixture_image("");
    let writer=WriterIdentity{image:&image,user:"0:0"};
    f.state.lock().unwrap().mounts=Some(json!([valid.clone()]));
    f.service.steam_check(req.clone()).await.unwrap();
    f.service.check_mounts(req.clone(),Some(writer)).await.unwrap();
    let other=format!("sha256:{}","b".repeat(64));
    assert!(f.service.check_mounts(req.clone(),Some(WriterIdentity{image:&other,user:"0:0"})).await.is_err());
    // 实际容器的无关子目录挂载不拦；定义里占用本次加载器目录的挂载直接拒绝。
    f.state.lock().unwrap().mounts=Some(json!([valid.clone(),{"Type":"bind","Source":game,"Destination":"/data/world","RW":true}]));
    f.service.check_mounts(req.clone(),Some(writer)).await.unwrap();
    // 镜像 VOLUME 生成的匿名卷实际挂在 /data/mods 上：宿主写入成功而游戏看不到 JAR，受管与直接写入都拒绝。
    f.state.lock().unwrap().mounts=Some(json!([valid.clone(),{"Type":"volume","Name":"anonymous","Source":"/var/lib/docker/volumes/anonymous/_data","Destination":"/data/mods","RW":true}]));
    for denied in [f.service.steam_check(req.clone()).await.unwrap_err(), f.service.check_mounts(req.clone(),Some(writer)).await.unwrap_err()] {
        assert!(denied.message.contains("/data/mods"),"{denied}");
    }
    let mut plugins=req.clone();
    plugins.minecraft.as_mut().unwrap().folder=Some("plugins".into());
    f.service.steam_check(plugins.clone()).await.unwrap();
    f.state.lock().unwrap().mounts=Some(json!([valid.clone()]));
    let configure=|mounts: serde_json::Value| {
        let guard=f.service.store.lock().unwrap();
        let mut data=guard.read().unwrap();
        data.instances.get_mut(&f.id).unwrap().instance.config=serde_json::from_value(json!({"mode":"docker","image":"ghcr.io/example/purpur:latest",
            "args":["java","-jar","purpur.jar"],"workingDir":"/data","mounts":mounts})).unwrap();
        guard.write(&data).unwrap();
    };
    configure(json!([{"target":"/data","source":game,"readOnly":false},{"target":"/data/mods","source":game}]));
    f.service.check_mounts(plugins.clone(),Some(writer)).await.unwrap();
    assert!(f.service.check_mounts(req.clone(),Some(writer)).await.is_err());
    configure(json!([{"target":"/data","source":game,"readOnly":false}]));
    // 原容器以 USER 1000 运行而目录属于 0:0：助手不会以 root 代写；无法核实 uid:gid 的写法同样拒绝。
    for (container_user,image_user,allowed) in [("1000:1000","",false),("1000","",false),("minecraft","",false),("","1000:1000",false),("0:0","1000:1000",true),("","",true)] {
        let mut state=f.state.lock().unwrap();
        state.container_user=container_user.into();
        state.image_user=image_user.into();
        drop(state);
        let result=f.service.check_mounts(req.clone(),Some(writer)).await;
        assert_eq!(result.is_ok(),allowed,"{container_user}/{image_user}");
        if let Err(denied)=result {
            assert!(denied.message.contains("运行用户"),"{denied}");
        }
    }
    // 助手镜像：非 amd64 ABI 与 /data 之外的 VOLUME 声明在创建助手之前拒绝。
    for (architecture,volumes,allowed) in [("arm64",json!({}),false),("amd64",json!({"/cache":{}}),false),("amd64",json!({"/data/mods":{}}),false),("amd64",json!({"/data":{}}),true)] {
        let mut state=f.state.lock().unwrap();
        state.architecture=architecture.into();
        state.volumes=volumes.clone();
        drop(state);
        assert_eq!(f.service.check_mounts(req.clone(),Some(writer)).await.is_ok(),allowed,"{architecture} {volumes}");
    }
    {
        let mut state=f.state.lock().unwrap();
        state.architecture=String::new();
        state.volumes=serde_json::Value::Null;
        state.container_user=String::new();
        state.image_user=String::new();
    }
    f.state.lock().unwrap().running=true;
    assert!(f.service.check_mounts(req.clone(),Some(writer)).await.is_err());
    f.set_exited(0,false);
    f.service.steam_check(req.clone()).await.unwrap();
    let mut wrong_revision=req.clone();
    wrong_revision.revision=Some("2".into());
    assert!(f.service.check_mounts(wrong_revision,Some(writer)).await.is_err());
    assert!(f.service.start_internal(f.id,true).await.is_err());
    assert_eq!(f.starts(),0);
    // 实例镜像查询只回报原容器实际的完整镜像 ID、Engine 与可核实的运行用户。
    let query=||crate::steam_helper::minecraft::InstanceImage{instance_id:f.id,revision:"1".into()};
    assert_eq!(crate::steam_helper::minecraft::instance_image(&f.service,&query()).await.unwrap(),json!({"instanceId":f.id,"engineId":"events-engine","imageId":image,"user":"0:0"}));
    f.state.lock().unwrap().image="not-a-digest".into();
    assert!(crate::steam_helper::minecraft::instance_image(&f.service,&query()).await.is_err());
    f.state.lock().unwrap().image=String::new();
    f.state.lock().unwrap().container_user="1000".into();
    assert!(crate::steam_helper::minecraft::instance_image(&f.service,&query()).await.is_err());
    f.state.lock().unwrap().container_user="1000:1000".into();
    assert_eq!(crate::steam_helper::minecraft::instance_image(&f.service,&query()).await.unwrap()["user"],"1000:1000");
    f.state.lock().unwrap().container_user=String::new();
    f.state.lock().unwrap().architecture="arm64".into();
    assert!(crate::steam_helper::minecraft::instance_image(&f.service,&query()).await.is_err());
    f.state.lock().unwrap().architecture=String::new();
    assert!(crate::steam_helper::minecraft::instance_image(&f.service,&crate::steam_helper::minecraft::InstanceImage{instance_id:f.id,revision:"2".into()}).await.is_err());
    f.state.lock().unwrap().mounts=Some(json!([]));
    assert!(crate::steam_helper::minecraft::instance_image(&f.service,&query()).await.is_ok());
    f.state.lock().unwrap().mounts=Some(json!([valid]));
    leases.lock().unwrap().release(task,&scope).unwrap();
    assert!(f.service.check_mounts(req,Some(writer)).await.is_err());
    f.server.abort();
}


fn crash_policy() -> crate::events::EventPolicy {
    let mut policy = crate::events::EventPolicy::default();
    policy.crash_restart.enabled = true;
    policy.crash_restart.delay_seconds = 1;
    policy.crash_restart.max_retries = 2;
    policy
}

#[tokio::test]
async fn events_get_and_save_validate_persist_and_reset_circuit() {
    let f = fixture("probe").await;
    assert!(f.service.events_get(Uuid::new_v4()).is_err());
    let mut bad = crash_policy();
    bad.crash_restart.delay_seconds = 0;
    assert!(f
        .service
        .events_save(f.id, bad, false)
        .unwrap_err()
        .message
        .contains("delaySeconds"));

    let mut policy = crash_policy();
    policy.auto_start.enabled = true;
    policy.auto_start.delay_seconds = 5;
    f.persist_event_state(|state| {
        state.crash_retries = 4;
        state.circuit_open = true;
        state.circuit_reason = Some("历史熔断".into());
    });
    let view = f.service.events_save(f.id, policy.clone(), false).unwrap();
    assert_eq!(view["instanceId"], f.id.to_string());
    assert_eq!(view["events"]["crashRestart"]["delaySeconds"], 1);
    assert_eq!(view["eventState"]["crashRetries"], 4);
    assert_eq!(view["eventState"]["circuitOpen"], true);
    assert_eq!(view["eventState"]["pendingRestartAtMs"], serde_json::Value::Null);
    let read = f.events_get();
    assert_eq!(read["events"]["autoStart"]["enabled"], true);
    assert_eq!(read["eventState"]["circuitReason"], "历史熔断");
    let reset = f.service.events_save(f.id, policy.clone(), true).unwrap();
    assert_eq!(reset["eventState"]["crashRetries"], 0);
    assert_eq!(reset["eventState"]["circuitOpen"], false);
    assert_eq!(reset["eventState"]["circuitReason"], serde_json::Value::Null);
    f.server.abort();
}

#[tokio::test]
async fn unexpected_exit_triggers_restart_then_updates_state_and_oom_counts() {
    let f = fixture("probe").await;
    f.service.events_save(f.id, crash_policy(), false).unwrap();
    // 非零退出码崩溃。
    f.set_exited(7, false);
    supervise_once(&f.service).await.unwrap();
    f.until("非零退出后自动重启", || {
        f.starts() == 1
            && f.entry_snapshot().event_state.last_event.as_ref().map(|e| e.outcome.as_str()) == Some("restarted")
    })
    .await;
    let entry = f.entry_snapshot();
    assert_eq!(entry.event_state.crash_retries, 1);
    assert_eq!(entry.instance.state, crate::model::State::Running);
    let last = entry.event_state.last_event.unwrap();
    assert_eq!(last.kind, "crash_restart");
    assert_eq!(last.attempt, Some(1));
    assert_eq!(last.exit_code, Some(7));
    assert_eq!(last.message, "异常退出后第 1 次自动重启已启动");

    // OOM 即使退出码为 0 也算崩溃。
    let new_run_id = f.entry_snapshot().instance.run.unwrap().run_id;
    f.set_exited(0, true);
    // 等待巡检发现新的退出代次并完成重启。
    supervise_once(&f.service).await.unwrap();
    f.until("OOM 后第二次自动重启", || {
        f.starts() == 2
            && f.entry_snapshot().event_state.crash_retries == 2
    })
    .await;
    let _ = new_run_id;
    f.server.abort();
}

#[tokio::test]
async fn circuit_opens_after_max_retries_and_manual_stop_never_restarts() {
    let f = fixture("probe").await;
    f.service.events_save(f.id, crash_policy(), false).unwrap();
    // 已累计 2 次重启（上限 2），本次退出应熔断。
    f.set_exited(1, false);
    f.persist_event_state(|state| state.crash_retries = 2);
    supervise_once(&f.service).await.unwrap();
    f.until("熔断记录", || {
        f.entry_snapshot().event_state.circuit_open
    })
    .await;
    let entry = f.entry_snapshot();
    assert_eq!(f.starts(), 0);
    assert!(entry.event_state.circuit_open);
    assert!(entry.event_state.circuit_reason.unwrap().contains("上限 2 次"));
    assert_eq!(
        entry.event_state.last_event.unwrap().outcome,
        "circuit_open"
    );
    assert!(entry.event_state.pending_restart_at_ms.is_none());
    // 再次巡检不重复触发。
    supervise_once(&f.service).await.unwrap();
    sleep(Duration::from_millis(200)).await;
    assert_eq!(f.starts(), 0);
    f.server.abort();
}

#[tokio::test]
async fn manual_stop_marks_run_and_suppresses_crash_restart() {
    let f = fixture("probe").await;
    f.service.events_save(f.id, crash_policy(), false).unwrap();
    // 预置已知 run_id 的退出代次（started_at 与 mock 一致，refresh 保留 run_id）。
    f.set_exited(3, false);
    let (run_id, started_at, started_ms, exited_ms) = {
        let state = f.state.lock().unwrap();
        let run_id = Uuid::new_v4();
        let guard = f.service.store.lock().unwrap();
        let mut data = guard.read().unwrap();
        let entry = data.instances.get_mut(&f.id).unwrap();
        entry.instance.state = crate::model::State::Exited;
        entry.instance.run = Some(crate::model::Run {
            run_id,
            mode: crate::model::Mode::Docker,
            state: crate::model::State::Exited,
            container_id: f.cid(),
            started_at: state.started_at.clone(),
            started_at_ms: Some(
                chrono::DateTime::parse_from_rfc3339(&state.started_at)
                    .unwrap()
                    .timestamp_millis(),
            ),
            exited_at_ms: Some(
                chrono::DateTime::parse_from_rfc3339(&state.finished_at)
                    .unwrap()
                    .timestamp_millis(),
            ),
            exit_code: Some(3),
            error: None,
            oom_killed: false,
        });
        let started_at = state.started_at.clone();
        let started_ms = chrono::DateTime::parse_from_rfc3339(&started_at)
            .unwrap()
            .timestamp_millis();
        let exited_ms = chrono::DateTime::parse_from_rfc3339(&state.finished_at)
            .unwrap()
            .timestamp_millis();
        guard.write(&data).unwrap();
        (run_id, started_at, started_ms, exited_ms)
    };
    // 手动停止标记（等价于 execute Stop/forceStop 受理写入）后固定不触发崩溃重启。
    f.service.mark_manual_stop(f.id, run_id).unwrap();
    supervise_once(&f.service).await.unwrap();
    sleep(Duration::from_millis(300)).await;
    assert_eq!(f.starts(), 0, "手动停止的代次不得自动重启");
    let entry = f.entry_snapshot();
    assert_eq!(entry.manual_stop_run_id, Some(run_id));
    assert!(entry.event_state.last_event.is_none());
    // 相同条件下去掉手动标记：同 run_id 也不重复触发，只判定一次。
    {
        let guard = f.service.store.lock().unwrap();
        let mut data = guard.read().unwrap();
        let entry = data.instances.get_mut(&f.id).unwrap();
        entry.manual_stop_run_id = None;
        guard.write(&data).unwrap();
    }
    supervise_once(&f.service).await.unwrap();
    f.until("去标记后自动重启", || f.starts() == 1).await;
    // 重启完成后再次巡检：运行中的新一代次不再触发。
    sleep(Duration::from_millis(200)).await;
    supervise_once(&f.service).await.unwrap();
    sleep(Duration::from_millis(200)).await;
    assert_eq!(f.starts(), 1, "同一退出代次不得重复触发崩溃重启");
    let _ = (started_at, started_ms, exited_ms);
    f.server.abort();
}

#[tokio::test]
async fn agent_boot_starts_stopped_instances_once_per_boot_id() {
    let f = fixture("probe").await;
    let mut policy = crate::events::EventPolicy::default();
    policy.auto_start.enabled = true;
    policy.auto_start.delay_seconds = 0;
    f.service.events_save(f.id, policy, false).unwrap();

    f.set_exited(0, false);
    trigger_agent_boot(&f.service, "boot-1").await;
    f.until("随 Agent 自启动", || {
        f.starts() == 1
            && f.entry_snapshot().event_state.last_event.as_ref().map(|e| e.outcome.as_str()) == Some("started")
    })
    .await;
    let entry = f.entry_snapshot();
    assert_eq!(entry.instance.state, crate::model::State::Running);
    assert_eq!(
        entry.event_state.last_event.unwrap().message,
        "Agent 启动后已自动启动"
    );
    {
        let guard = f.service.store.lock().unwrap();
        let data = guard.read().unwrap();
        assert_eq!(data.last_autostart_boot_id.as_deref(), Some("boot-1"));
    }
    // 同一 boot_id 去重：不重复启动。
    trigger_agent_boot(&f.service, "boot-1").await;
    sleep(Duration::from_millis(200)).await;
    assert_eq!(f.starts(), 1);
    // 新 boot_id 但实例已在运行：记录 skipped，不重复启动。
    trigger_agent_boot(&f.service, "boot-2").await;
    f.until("运行中跳过记录", || {
        f.entry_snapshot().event_state.last_event.as_ref().map(|e| e.outcome.as_str()) == Some("skipped")
    })
    .await;
    assert_eq!(f.starts(), 1);
    assert_eq!(
        f.entry_snapshot().event_state.last_event.unwrap().message,
        "实例已在运行或有在途操作，未重复启动"
    );
    {
        let guard = f.service.store.lock().unwrap();
        let data = guard.read().unwrap();
        assert_eq!(data.last_autostart_boot_id.as_deref(), Some("boot-2"));
    }
    // 空 boot_id 直接跳过。
    trigger_agent_boot(&f.service, "").await;
    sleep(Duration::from_millis(100)).await;
    assert_eq!(f.starts(), 1);
    f.server.abort();
}
