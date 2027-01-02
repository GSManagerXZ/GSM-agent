use super::*;
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::UnixListener,
};

#[tokio::test]
async fn complete_start_failure_releases_intent_but_transport_absence_does_not() {
    use std::{fs, os::unix::fs::PermissionsExt};
    let root = tempfile::tempdir().unwrap();
    let node = Uuid::new_v4();
    let node_file = root.path().join("node-identity.json");
    fs::write(&node_file, json!({"nodeId":node}).to_string()).unwrap();
    fs::set_permissions(&node_file, fs::Permissions::from_mode(0o600)).unwrap();
    let socket = root.path().join("test.sock");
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
    let id = Uuid::new_v4();
    let config: Config =
        serde_json::from_value(json!({"mode":"docker","image":"test:local"})).unwrap();
    let quota = crate::storage_gate::fixture(root.path(), id);
    assert!(
        service
            .check_storage(id, &config)
            .unwrap_err()
            .message
            .contains("磁盘用量超限")
    );
    quota.execute("UPDATE policies SET quota=NULL", []).unwrap();
    service.check_storage(id, &config).unwrap();
    let cid = "a".repeat(64);
    let binding = Binding {
        nonce: Uuid::new_v4(),
        digest: digest(&config).unwrap(),
        container_id: Some(cid.clone()),
        resource_unverified: false,
    };
    let expected_labels = labels(node, id, &binding);
    data.engine = Some(EngineBinding {
        socket_path: socket.clone(),
        id: "fixture-engine".into(),
    });
    data.instances.insert(
        id,
        Entry {
            instance: Instance {
                instance_id: id,
                name: "probe".into(),
                revision: 1,
                state: State::Stopped,
                config,
                run: None,
                error: None,
            },
            binding: Some(binding),
            history: Default::default(),
            events: Default::default(),
            event_state: Default::default(),
            manual_stop_run_id: None,
            last_handled_crash_run_id: None,
        },
    );
    for task in ["first", "explicit-retry", "create-without-reply"] {
        data.operations.insert(
            task.into(),
            Operation {
                instance_id: id,
                digest: task.into(),
                phase: None,
                result: None,
            },
        );
    }
    guard.write(&data).unwrap();
    let listener_cid = cid.clone();
    let server = tokio::spawn(async move {
        let starts = AtomicUsize::new(0);
        loop {
            let (io, _) = listener.accept().await.unwrap();
            let mut reader = BufReader::new(io);
            let mut line = String::new();
            reader.read_line(&mut line).await.unwrap();
            let path = line.split_whitespace().nth(1).unwrap().to_owned();
            let mut content_length = 0;
            loop {
                line.clear();
                reader.read_line(&mut line).await.unwrap();
                if line.trim().is_empty() {
                    break;
                }
                if let Some((key, len)) = line.split_once(':')
                    && key.eq_ignore_ascii_case("content-length")
                {
                    content_length = len.trim().parse::<usize>().unwrap();
                }
            }
            if content_length > 0 {
                reader
                    .read_exact(&mut vec![0; content_length])
                    .await
                    .unwrap();
            }
            let (status, api, body) = match path.as_str() {
                "/_ping" => ("200 OK", "API-Version: 1.44\r\n", "OK".into()),
                "/version" => ("200 OK", "", json!({"Version":"fixture","ApiVersion":"1.44","MinAPIVersion":"1.43","Os":"linux"}).to_string()),
                "/v1.44/info" => ("200 OK", "", json!({"ID":"fixture-engine","OSType":"linux","ServerVersion":"fixture"}).to_string()),
                s if s.contains("/attach?") => ("503 Service Unavailable", "", "{}".into()),
                s if s.ends_with("/start") => if starts.fetch_add(1, Ordering::Relaxed) == 0 {
                    ("500 Internal Server Error", "", json!({"message":"port already allocated"}).to_string())
                } else { ("204 No Content", "", String::new()) },
                s if s.contains("/containers/create?") => continue,
                s if s.contains("/containers/json?") => {
                    let matches = s.contains(&expected_labels[NONCE]);
                    let list = if matches { json!([{"Id":listener_cid,"Labels":expected_labels}]) } else { json!([]) };
                    ("200 OK", "", list.to_string())
                }
                s if s.ends_with("/json") => {
                    let running = starts.load(Ordering::Relaxed) >= 2;
                    let info = json!({"Id":listener_cid,"Image":"fixture-image",
                        "Config":{"Labels":expected_labels,"Tty":true,"OpenStdin":true,"StdinOnce":false},
                        "HostConfig":{"AutoRemove":false,"NetworkMode":"bridge"},
                        "State":{"Status":if running {"running"} else {"created"},"Running":running,"Restarting":false,
                            "Paused":false,"Dead":false,"OOMKilled":false,"ExitCode":0,"Error":"",
                            "StartedAt":if running {"2026-12-06T00:00:00Z"} else {"0001-01-01T00:00:00Z"},
                            "FinishedAt":"0001-01-01T00:00:00Z"}});
                    ("200 OK", "", info.to_string())
                }
                _ => panic!("unexpected mock HTTP path {path}"),
            };
            let wire = format!(
                "HTTP/1.1 {status}\r\n{api}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            reader.get_mut().write_all(wire.as_bytes()).await.unwrap();
        }
    });
    let (engine, _) = service.engine(&data).await.unwrap();
    let target = Target {
        instance_id: id,
        run_id: None,
        stop_input: String::new(),
    };
    let current = service.observe(&engine, &data, id).await.unwrap();
    let error = service
        .execute(
            &guard,
            &mut data,
            &engine,
            "first",
            Lifecycle::Start,
            &target,
            current,
        )
        .await
        .unwrap_err();
    assert!(error.is_unavailable());
    assert!(error.message.contains("port already allocated"));
    let mut data = guard.read().unwrap();
    assert!(data.operations["first"].phase.is_none());
    assert!(data.operations["first"].result.as_ref().unwrap().is_err());
    let current = service.observe(&engine, &data, id).await.unwrap();
    let next = service
        .execute(
            &guard,
            &mut data,
            &engine,
            "explicit-retry",
            Lifecycle::Start,
            &target,
            current,
        )
        .await
        .unwrap();
    assert_eq!(next["state"], "running");

    get_mut(&mut data, id).unwrap().binding = None;
    let error = service
        .execute(
            &guard,
            &mut data,
            &engine,
            "create-without-reply",
            Lifecycle::Start,
            &target,
            None,
        )
        .await
        .unwrap_err();
    assert!(!error.is_unavailable());
    let mut data = guard.read().unwrap();
    assert!(
        service
            .refresh(&engine, &guard, &mut data, id)
            .await
            .unwrap()
            .is_none()
    );
    assert!(matches!(
        data.operations["create-without-reply"].phase,
        Some(Phase::Creating)
    ));
    assert!(data.operations["create-without-reply"].result.is_none());
    server.abort();
    assert!(server.await.unwrap_err().is_cancelled());
}

#[tokio::test]
async fn immediate_stop_reaches_exact_container_before_normal_stop_returns() {
    use std::{fs, os::unix::fs::PermissionsExt, sync::Arc};
    use tokio::sync::Notify;
    let root = tempfile::tempdir().unwrap();
    let node = Uuid::new_v4();
    let node_file = root.path().join("node-identity.json");
    fs::write(&node_file, json!({"nodeId":node}).to_string()).unwrap();
    fs::set_permissions(&node_file, fs::Permissions::from_mode(0o600)).unwrap();
    let socket = root.path().join("test.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let service = Service::new(
        root.path(),
        &Settings {
            socket_path: socket.clone(),
        },
    )
    .unwrap();
    let mut data = Data::default();
    let config: Config =
        serde_json::from_value(json!({"mode":"docker","image":"fixture"})).unwrap();
    let (id, run) = (Uuid::new_v4(), Uuid::new_v4());
    let cid = "c".repeat(64);
    let stamp = "2026-12-06T00:00:00.000000000Z";
    let binding = Binding {
        nonce: Uuid::new_v4(),
        digest: digest(&config).unwrap(),
        container_id: Some(cid.clone()),
        resource_unverified: false,
    };
    let labels = labels(node, id, &binding);
    data.instances.insert(
        id,
        Entry {
            instance: Instance {
                instance_id: id,
                name: "probe".into(),
                revision: 1,
                state: State::Running,
                config,
                run: None,
                error: None,
            },
            binding: Some(binding),
            history: Default::default(),
            events: Default::default(),
            event_state: Default::default(),
            manual_stop_run_id: None,
            last_handled_crash_run_id: None,
        },
    );
    let normal_entered = Arc::new(Notify::new());
    let complete_normal = Arc::new(Notify::new());
    let fixture = {
        let (normal_entered, complete_normal, cid) =
            (normal_entered.clone(), complete_normal.clone(), cid.clone());
        tokio::spawn(async move {
            let mut sockets = tokio::task::JoinSet::new();
            loop {
                let (stream, _) = listener.accept().await.unwrap();
                let (labels, normal_entered, complete_normal, cid) = (
                    labels.clone(),
                    normal_entered.clone(),
                    complete_normal.clone(),
                    cid.clone(),
                );
                sockets.spawn(async move {
                    let mut stream = BufReader::new(stream);
                    let mut line = String::new();
                    stream.read_line(&mut line).await.unwrap();
                    let path = line.split_whitespace().nth(1).unwrap().to_owned();
                    while { line.clear(); stream.read_line(&mut line).await.unwrap(); !line.trim().is_empty() } {}
                    let (status, api, body) = match path.as_str() {
                        "/_ping" => ("200 OK", "API-Version: 1.44\r\n", "OK".into()),
                        "/version" => ("200 OK", "", json!({"Version":"fixture","ApiVersion":"1.44","MinAPIVersion":"1.43","Os":"linux"}).to_string()),
                        "/v1.44/info" => ("200 OK", "", json!({"ID":"fixture-engine","OSType":"linux","ServerVersion":"fixture"}).to_string()),
                        p if p.contains("/containers/json?") => ("200 OK", "", json!([{"Id":cid,"Labels":labels}]).to_string()),
                        p if p == format!("/v1.44/containers/{cid}/json") => ("200 OK", "", json!({"Id":cid,"Image":"fixture","Config":{"Labels":labels,"Tty":true,"OpenStdin":true,"StdinOnce":false},"HostConfig":{"AutoRemove":false,"NetworkMode":"bridge"},"State":{"Status":"running","Running":true,"Restarting":false,"Paused":false,"Dead":false,"OOMKilled":false,"ExitCode":0,"Error":"","StartedAt":stamp,"FinishedAt":"0001-01-01T00:00:00Z"}}).to_string()),
                        p if p == format!("/v1.44/containers/{cid}/stop?t={STOP_SECS}") => { normal_entered.notify_one(); complete_normal.notified().await; ("204 No Content", "", String::new()) },
                        p if p == format!("/v1.44/containers/{cid}/kill?signal=SIGKILL") => ("204 No Content", "", String::new()),
                        _ => panic!("unexpected API path {path}"),
                    };
                    stream.get_mut().write_all(format!("HTTP/1.1 {status}\r\n{api}Content-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes()).await.unwrap();
                });
            }
        })
    };
    let (engine, _) = service.engine(&data).await.unwrap();
    let stop = service.stop_wait(&engine, &data, id, run, &cid, stamp);
    let control = async {
        normal_entered.notified().await;
        assert!(
            service
                .stop_control
                .request(id, Uuid::new_v4())
                .await
                .is_err()
        );
        service.stop_control.request(id, run).await.unwrap();
        complete_normal.notify_one();
    };
    let (result, ()) = tokio::time::timeout(std::time::Duration::from_secs(4), async {
        tokio::join!(stop, control)
    })
    .await
    .unwrap();
    let (reply, forced) = result.unwrap();
    assert!(reply.is_ok() && forced);
    fixture.abort();
}

#[tokio::test]
async fn requested_limits_require_capability_clean_create_and_matching_inspect_before_start() {
    use std::{fs, os::unix::fs::PermissionsExt};
    for (cpu_support, cpuset_support, warnings, inspected_cpu, cpuset, network, should_start) in [
        (false, true, json!([]), 250_000_000, "0,2,4", "host", false),
        (true, false, json!([]), 250_000_000, "0,2,4", "host", false),
        (
            true,
            true,
            json!(["CFS quota cannot be used"]),
            250_000_000,
            "0,2,4",
            "host",
            false,
        ),
        (true, true, json!([]), 0, "0,2,4", "host", false),
        (true, true, json!([]), 250_000_000, "0,2", "host", false),
        (true, true, json!([]), 250_000_000, "0,2,4", "bridge", false),
        (true, true, json!(null), 250_000_000, "0,2,4", "host", true),
    ] {
        let root = tempfile::tempdir().unwrap();
        let node = Uuid::new_v4();
        let node_file = root.path().join("node-identity.json");
        fs::write(&node_file, json!({"nodeId":node}).to_string()).unwrap();
        fs::set_permissions(&node_file, fs::Permissions::from_mode(0o600)).unwrap();
        let socket = root.path().join("test.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let service = Service::new(
            root.path(),
            &Settings {
                socket_path: socket.clone(),
            },
        )
        .unwrap();
        let saved = service.save(serde_json::from_value(json!({"name":"probe","config":{"mode":"docker","image":"test:local","cpuCores":[0.0,2,4],"networkMode":"host","limits":{"cpuMillicores":250}}})).unwrap()).unwrap();
        let id = saved["instanceId"].as_str().unwrap().parse().unwrap();
        let guard = service.store.lock().unwrap();
        let mut data = guard.read().unwrap();
        data.engine = Some(EngineBinding {
            socket_path: socket,
            id: "quota-engine".into(),
        });
        data.operations.insert(
            "quota".into(),
            Operation {
                instance_id: id,
                digest: "test".into(),
                phase: None,
                result: None,
            },
        );
        guard.write(&data).unwrap();
        let cid = "a".repeat(64);
        let seen = std::sync::Arc::new(AtomicUsize::new(0));
        let counts = seen.clone();
        let server = tokio::spawn(async move {
            let mut labels = json!({});
            let mut running = false;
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
                        length = len.trim().parse().unwrap();
                    }
                }
                let mut body = vec![0; length];
                reader.read_exact(&mut body).await.unwrap();
                let (status, api, body) = match path.as_str() {
                    "/_ping" => ("200 OK", "API-Version: 1.44\r\n", "OK".into()),
                    "/version" => ("200 OK", "", json!({"Version":"fixture","ApiVersion":"1.44","MinAPIVersion":"1.43","Os":"linux"}).to_string()),
                    "/v1.44/info" => ("200 OK", "", json!({"ID":"quota-engine","OSType":"linux","ServerVersion":"fixture","CpuCfsPeriod":true,"CpuCfsQuota":cpu_support,"CPUSet":cpuset_support}).to_string()),
                    s if s.contains("/containers/create?") => {
                        counts.fetch_or(1, Ordering::Relaxed);
                        let request: Value = serde_json::from_slice(&body).unwrap();
                        assert_eq!(request["HostConfig"]["NanoCpus"], 250_000_000);
                        assert_eq!(request["HostConfig"]["CpusetCpus"], "0,2,4");
                        assert_eq!(request["HostConfig"]["NetworkMode"], "host");
                        labels = request["Labels"].clone();
                        ("201 Created", "", json!({"Id":cid,"Warnings":warnings}).to_string())
                    }
                    s if s.contains("/attach?") => ("503 Service Unavailable", "", "{}".into()),
                    s if s.ends_with("/start") => {
                        counts.fetch_or(2, Ordering::Relaxed);
                        running = true;
                        ("204 No Content", "", String::new())
                    }
                    s if s.contains("/containers/json?") => ("200 OK", "", json!([{"Id":cid,"Labels":labels}]).to_string()),
                    s if s.ends_with("/json") => ("200 OK", "", json!({
                        "Id":cid,"Image":"fixture-image",
                        "Config":{"Labels":labels,"Tty":true,"OpenStdin":true,"StdinOnce":false},
                        "HostConfig":{"AutoRemove":false,"NanoCpus":inspected_cpu,"CpusetCpus":cpuset,"NetworkMode":network},
                        "State":{"Status":if running {"running"} else {"created"},"Running":running,
                        "Restarting":false,"Paused":false,"Dead":false,"OOMKilled":false,"ExitCode":0,"Error":"",
                        "StartedAt":if running {"2026-12-06T00:00:00Z"} else {"0001-01-01T00:00:00Z"},
                        "FinishedAt":"0001-01-01T00:00:00Z"}}).to_string()),
                    _ => panic!("unexpected mock HTTP path {path}"),
                };
                let wire = format!(
                    "HTTP/1.1 {status}\r\n{api}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                reader.get_mut().write_all(wire.as_bytes()).await.unwrap();
            }
        });
        let (engine, _) = service.engine(&data).await.unwrap();
        let result = service
            .execute(
                &guard,
                &mut data,
                &engine,
                "quota",
                Lifecycle::Start,
                &Target {
                    instance_id: id,
                    run_id: None,
                    stop_input: String::new(),
                },
                None,
            )
            .await;
        assert_eq!(
            seen.load(Ordering::Relaxed),
            if should_start {
                3
            } else {
                usize::from(cpu_support && cpuset_support)
            }
        );
        if should_start {
            assert_eq!(result.unwrap()["state"], "running");
            assert!(
                !data.instances[&id]
                    .binding
                    .as_ref()
                    .unwrap()
                    .resource_unverified
            );
            drop(guard);
            let next_config = serde_json::from_value(json!({
                "instanceId": id, "name": "probe",
                "config": {"mode":"docker", "image":"test:local", "limits":{"cpuMillicores":500}}
            }))
            .unwrap();
            service.save(next_config).unwrap();
            let view = service.query(Some(id)).await.unwrap();
            assert_eq!(view["config"]["limits"]["cpuMillicores"], 500);
            assert_eq!(view["config"]["cpuCores"], json!([0, 2, 4]));
            assert_eq!(view["config"]["networkMode"], "host");
            assert_eq!(view["runningLimits"], json!({"cpuMillicores":250}));
            assert_eq!(service.query(None).await.unwrap()["instances"][0], view);
        } else {
            assert!(result.unwrap_err().is_unavailable());
            if cpu_support && cpuset_support {
                assert!(
                    guard.read().unwrap().instances[&id]
                        .binding
                        .as_ref()
                        .unwrap()
                        .resource_unverified
                );
            } else {
                assert!(data.instances[&id].binding.is_none());
            }
        }
        server.abort();
        assert!(server.await.unwrap_err().is_cancelled());
    }
}

#[test]
fn legacy_configs_reproduce_summary_and_digest_without_optional_limits() {
    let prior = r#"{"mode":"docker","image":"probe","args":[],"ports":[],"mounts":[]}"#;
    let mut config: Config = serde_json::from_str(prior).unwrap();
    assert_eq!(serde_json::to_string(&config).unwrap(), prior);
    let old_digest = hex::encode(Sha256::digest(prior.as_bytes()));
    assert_eq!(digest(&config).unwrap(), old_digest);
    config.limits.cpu_millicores = Some(100);
    assert_ne!(digest(&config).unwrap(), old_digest);
    assert_eq!(
        serde_json::to_value(&config).unwrap()["limits"]["cpuMillicores"],
        100
    );
}
