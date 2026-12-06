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
    let cid = "a".repeat(64);
    let binding = Binding {
        nonce: Uuid::new_v4(),
        digest: digest(&config).unwrap(),
        container_id: Some(cid.clone()),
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
                        "HostConfig":{"AutoRemove":false},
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
