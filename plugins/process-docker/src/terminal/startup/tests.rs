use super::*;
use crate::{
    model::{Binding, Settings},
    reconcile::{digest, labels},
};
use journal::Record;
use serde_json::json;
use std::{
    fs,
    os::unix::fs::PermissionsExt,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::{UnixListener, UnixStream},
    sync::oneshot,
};

#[derive(Clone, Copy, PartialEq)]
enum Case {
    Fast,
    Late,
    Overflow,
    Competing,
    LostReply,
}

#[derive(Default)]
struct Signals {
    starts: AtomicUsize,
    exited: AtomicBool,
}

// 让模拟 Engine 在发送 204 之前同步写完 TTY；若等待启动回执才读，溢出用例会死锁。
async fn mock(
    listener: UnixListener,
    case: Case,
    cid: String,
    labels: std::collections::BTreeMap<String, String>,
    state: Arc<Signals>,
    late: oneshot::Sender<UnixStream>,
) {
    let mut late = Some(late);
    let mut attach = None;
    let mut history = String::new();
    let mut started = String::new();
    let event = |action: &str| {
        format!(
            "{}\n",
            json!({"Actor":{"ID":cid},"Action":action,"Type":"container","timeNano":now().unwrap()})
        )
    };
    loop {
        let (mut io, _) = listener.accept().await.unwrap();
        let mut lines = BufReader::new(&mut io).lines();
        let request = lines.next_line().await.unwrap().unwrap();
        let path = request.split_whitespace().nth(1).unwrap();
        while !lines.next_line().await.unwrap().unwrap().is_empty() {}
        let mut status = "200 OK";
        let body = match path {
            "/_ping" => "OK".to_owned(),
            "/version" => {
                json!({"Version":"test","ApiVersion":"1.44","MinAPIVersion":"1.43","Os":"linux"})
                    .to_string()
            }
            "/v1.44/info" => {
                json!({"ID":"capture","OSType":"linux","ServerVersion":"test"}).to_string()
            }
            p if p.contains("/containers/json?") => json!([{"Id":cid,"Labels":labels}]).to_string(),
            p if p == format!("/v1.44/containers/{cid}/json") => {
                let running = !started.is_empty() && !state.exited.load(Ordering::SeqCst);
                json!({"Id":cid,"Image":"probe","Config":{"Labels":labels,"Tty":true,"OpenStdin":true,"StdinOnce":false},
                    "HostConfig":{"AutoRemove":false,"NetworkMode":"bridge"},
                    "State":{"Status":if running {"running"} else {"exited"},"Running":running,"Restarting":false,"Paused":false,"Dead":false,"OOMKilled":false,"ExitCode":17,"Error":"","StartedAt":started,"FinishedAt":"0001-01-01T00:00:00Z"}}).to_string()
            }
            p if p
                == format!(
                    "/v1.44/containers/{cid}/attach?stream=true&logs=false&stdin=false&stdout=true&stderr=true"
                ) =>
            {
                assert!(history.is_empty());
                history += &event("attach");
                io.write_all(b"HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\nUpgrade: tcp\r\nContent-Type: application/vnd.docker.raw-stream\r\n\r\n").await.unwrap();
                attach = Some(io);
                continue;
            }
            p if p.starts_with("/v1.44/events?") => {
                assert!(p.contains(&cid));
                history.clone()
            }
            p if p == format!("/v1.44/containers/{cid}/start") => {
                assert_eq!(state.starts.fetch_add(1, Ordering::SeqCst), 0);
                let mut output = attach.take().unwrap();
                if case == Case::Competing {
                    history += &event("start");
                    history += &event("die");
                }
                started = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Nanos, true);
                history += &event("start");
                output.write_all(b"first").await.unwrap();
                if case == Case::Late {
                    late.take().unwrap().send(output).unwrap();
                } else {
                    if case == Case::Overflow {
                        output.write_all(&vec![b'x'; CAPACITY * 2]).await.unwrap();
                    }
                    output.write_all(b"last").await.unwrap();
                    drop(output);
                    state.exited.store(true, Ordering::SeqCst);
                    history += &event("die");
                }
                if case == Case::LostReply {
                    continue;
                }
                status = "204 No Content";
                String::new()
            }
            other => panic!("夹具不接受此路径：{other}"),
        };
        io.write_all(format!("HTTP/1.1 {status}\r\nAPI-Version: 1.44\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",body.len()).as_bytes()).await.unwrap();
    }
}

async fn exercise(case: Case) {
    let root = tempfile::tempdir().unwrap();
    let identity = root.path().join("node-identity.json");
    fs::write(&identity, json!({"nodeId":Uuid::new_v4()}).to_string()).unwrap();
    fs::set_permissions(&identity, fs::Permissions::from_mode(0o600)).unwrap();
    let socket_path = root.path().join("test.sock");
    let listener = UnixListener::bind(&socket_path).unwrap();
    let service = Service::new(root.path(), &Settings { socket_path }).unwrap();
    let id = Uuid::new_v4();
    service
        .save(
            serde_json::from_value(
                json!({"createId":id,"name":"probe","config":{"mode":"docker","image":"probe"}}),
            )
            .unwrap(),
        )
        .unwrap();
    let cid = "f".repeat(64);
    let guard = service.store.lock().unwrap();
    let mut data = guard.read().unwrap();
    let entry = data.instances.get_mut(&id).unwrap();
    let binding = Binding {
        nonce: Uuid::new_v4(),
        digest: digest(&entry.instance.config).unwrap(),
        container_id: Some(cid.clone()),
        resource_unverified: false,
    };
    let labels = labels(service.node, id, &binding);
    entry.binding = Some(binding);
    guard.write(&data).unwrap();
    drop(guard);
    let state = Arc::new(Signals::default());
    let (tx, rx) = oneshot::channel();
    let server = tokio::spawn(mock(listener, case, cid, labels, state.clone(), tx));
    let result = service.start_internal(id, true).await;
    assert_eq!(state.starts.load(Ordering::SeqCst), 1);
    if case == Case::LostReply {
        assert!(result.is_err());
    } else {
        result.unwrap();
    }
    let data = service.store.snapshot().unwrap();
    let run = data.instances[&id].instance.run.as_ref().unwrap();
    let log = Journal::new(service.terminal_dir(), id, run.run_id);
    if case == Case::Late {
        let mut output = rx.await.unwrap();
        assert!(log.claim().unwrap().is_none());
        while log.page(0).unwrap().is_empty() {
            sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(
            log.page(0).unwrap(),
            vec![Record::Output(1, b"first".to_vec())]
        );
        output.write_all(b"last").await.unwrap();
        drop(output);
        sleep(Duration::from_millis(50)).await;
        assert!(log.writing().unwrap(), "仅有 EOF 不应发布退出");
        state.exited.store(true, Ordering::SeqCst);
    }
    let mut tasks = std::mem::take(&mut *service.captures.lock().unwrap());
    while let Some(result) = tasks.join_next().await {
        result.unwrap();
    }
    assert!(!log.live().unwrap() && !log.writing().unwrap());
    server.abort();
    assert!(server.await.unwrap_err().is_cancelled());
    if matches!(case, Case::Competing | Case::LostReply) {
        assert!(
            log.page(0).unwrap().is_empty(),
            "争用或回执不明时不得发布暂存字节"
        );
        return;
    }
    let mut bytes = Vec::new();
    let mut cursor = 0;
    let mut gap = false;
    loop {
        let page = log.page(cursor).unwrap();
        assert!(!page.is_empty());
        for record in page {
            match record {
                Record::Output(seq, data) => {
                    assert_eq!(seq, cursor + 1);
                    cursor = seq;
                    bytes.extend(data);
                }
                Record::Gap(first) => {
                    gap = true;
                    cursor = first - 1;
                }
                Record::Exit(code) => {
                    assert_eq!(code, Some(17));
                    assert_eq!(gap, case == Case::Overflow);
                    if gap {
                        assert!(bytes.len() <= CAPACITY && bytes.ends_with(b"last"));
                    } else {
                        assert_eq!(bytes, b"firstlast");
                    }
                    assert_eq!(log.page(cursor).unwrap(), vec![Record::Exit(code)]);
                    return;
                }
            }
        }
    }
}

#[tokio::test]
async fn startup_handoff_before_reply_and_after_exit() {
    for case in [
        Case::Fast,
        Case::Late,
        Case::Overflow,
        Case::Competing,
        Case::LostReply,
    ] {
        timeout(Duration::from_secs(12), exercise(case))
            .await
            .unwrap();
    }
}
