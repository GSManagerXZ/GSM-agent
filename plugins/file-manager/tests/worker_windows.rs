#![cfg(windows)]

use gsm_plugin_sdk::{CallCode, HostFrame, WorkerFrame, read_frame, write_frame};
use serde_json::{Value, json};
use std::{path::Path, process::Stdio, time::Duration};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};

const NODE: &str = "7b836fb2-64e0-499a-a76b-99e738dfeb44";

struct Worker {
    child: Child,
    input: ChildStdin,
    output: ChildStdout,
    seq: u64,
}
impl Worker {
    async fn new(state: &Path) -> Self {
        Self::with_id(state, NODE).await
    }
    async fn with_id(state: &Path, node: &str) -> Self {
        std::fs::write(
            state.join("node-identity.json"),
            json!({"nodeId":node}).to_string(),
        )
        .unwrap();
        let mut child = Command::new(env!("CARGO_BIN_EXE_gsm-plugin-file-manager"))
            .env("GSM_NODE_STATE_DIRECTORY", state)
            .env(gsm_plugin_sdk::CONFIG_PATH_ENV, state.join("config.json"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let input = child.stdin.take().unwrap();
        let output = child.stdout.take().unwrap();
        let mut w = Self {
            child,
            input,
            output,
            seq: 0,
        };
        write_frame(
            &mut w.input,
            &HostFrame::Hello {
                ipc_major: 1,
                task_protocol: 1,
                stream_protocol: 1,
                reload_protocol: 1,
                bridge_protocol: 1,
                task_progress_protocol: 1,
                task_cancel_protocol: 1,
            },
        )
        .await
        .unwrap();
        assert!(matches!(w.receive().await, WorkerFrame::Ready { .. }));
        w
    }
    async fn receive(&mut self) -> WorkerFrame {
        tokio::time::timeout(Duration::from_secs(40), read_frame(&mut self.output))
            .await
            .unwrap()
            .unwrap()
            .unwrap()
    }
    async fn call(
        &mut self,
        action: &str,
        input: Value,
        task: bool,
    ) -> Result<Value, (CallCode, String)> {
        self.seq += 1;
        let seq = self.seq;
        write_frame(
            &mut self.input,
            &HostFrame::Call {
                sequence: seq,
                request_id: format!("test-{seq}"),
                action: action.into(),
                input: input.as_object().unwrap().clone(),
                task_id: task.then(|| format!("job-{seq}")),
                task_generation: (task
                    && (action == "file.instanceSave.task"
                        || action.starts_with("file.cloneDirectory")))
                .then_some(seq),
            },
        )
        .await
        .unwrap();
        match self.receive().await {
            WorkerFrame::Result {
                sequence, output, ..
            } if sequence == seq => Ok(Value::Object(output)),
            WorkerFrame::Error {
                sequence,
                code,
                message,
                ..
            } if sequence == seq => Err((code, message)),
            frame => panic!("unexpected frame {frame:?}"),
        }
    }
    async fn close(mut self) {
        write_frame(&mut self.input, &HostFrame::Shutdown)
            .await
            .unwrap();
        assert!(self.child.wait().await.unwrap().success());
    }

    async fn submit_batch(&mut self, scope: &Value, mut input: Value) -> Value {
        input["operation"] = json!("batch");
        self.submit("file.instance", scope, input).await
    }

    async fn submit(&mut self, name: &str, scope: &Value, mut input: Value) -> Value {
        use gsm_plugin_sdk::{TaskRequest, TaskSnapshot, TaskState};
        self.seq += 1;
        let seq = self.seq;
        if !scope.is_null() {
            input["scope"] = scope.clone();
        }
        write_frame(
            &mut self.input,
            &HostFrame::Call {
                sequence: seq,
                request_id: format!("batch-{seq}"),
                action: name.into(),
                input: input.as_object().unwrap().clone(),
                task_id: None,
                task_generation: None,
            },
        )
        .await
        .unwrap();
        let frame = self.receive().await;
        let WorkerFrame::TaskRequest {
            sequence,
            request:
                TaskRequest::Submit {
                    action,
                    request_id,
                    input,
                },
        } = frame
        else {
            panic!("未按预期提交持久任务：{frame:?}")
        };
        assert_eq!(
            action,
            name.strip_suffix(".submit")
                .map(str::to_owned)
                .unwrap_or_else(|| format!("{name}.task"))
        );
        assert_eq!(request_id, format!("batch-{seq}"));
        write_frame(
            &mut self.input,
            &HostFrame::TaskReply {
                sequence,
                result: Ok(TaskSnapshot {
                    task_id: format!("id-{seq}"),
                    plugin_id: "file.manager".into(),
                    action,
                    request_id,
                    state: TaskState::Queued,
                    created_at_ms: 1,
                    updated_at_ms: 1,
                    plugin_version: env!("CARGO_PKG_VERSION").into(),
                    generation: None,
                    output: None,
                    error: None,
                    cancellation_requested: None,
                }),
            },
        )
        .await
        .unwrap();
        let WorkerFrame::Result {
            sequence, output, ..
        } = self.receive().await
        else {
            panic!("缺少任务编号")
        };
        assert_eq!(sequence, seq);
        assert_eq!(output["taskId"], format!("id-{seq}"));
        Value::Object(input)
    }

    async fn batch(&mut self, scope: &Value, input: Value) -> Value {
        let queued = self.submit_batch(scope, input).await;
        self.call("file.instance.task", queued, true).await.unwrap()
    }
}

#[tokio::test]
async fn quota_worker_creates_disabled_config_and_keeps_existing_values() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("config.json");
    for (saved, enabled, minutes) in [
        (None, false, 60),
        (Some(json!({"runningScanIntervalMinutes":17})), false, 17),
        (
            Some(json!({"storageQuotaEnabled":true,"runningScanIntervalMinutes":45})),
            true,
            45,
        ),
        (Some(json!({"storageQuotaEnabled":false})), false, 60),
    ] {
        if let Some(config) = &saved {
            std::fs::write(&path, config.to_string())?;
        }
        let mut worker = Worker::new(temp.path()).await;
        let caps = worker
            .call("file.storageQuota.capabilities", json!({}), false)
            .await
            .unwrap();
        assert_eq!(caps["storageQuotaEnabled"], enabled);
        assert_eq!(caps["runningScanIntervalMinutes"], minutes);
        worker.close().await;
        assert_eq!(
            serde_json::from_slice::<Value>(&std::fs::read(&path)?)?,
            saved.unwrap_or_else(
                || json!({"storageQuotaEnabled":false,"runningScanIntervalMinutes":60})
            )
        );
    }
    Ok(())
}

#[tokio::test]
async fn clone_workers_exchange_only_a_ticket_and_persist_no_download_url() {
    use gsm_plugin_sdk::{StreamMethod, file_transfer as wire};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let src = tempfile::tempdir().unwrap();
    let dest = tempfile::tempdir().unwrap();
    let other = uuid::Uuid::new_v4().to_string();
    let mut source = Worker::new(src.path()).await;
    let mut target = Worker::with_id(dest.path(), &other).await;
    let game = src.path().join("game");
    std::fs::create_dir(&game).unwrap();
    std::fs::write(game.join("map"), b"abc").unwrap();
    let bound = source
        .call(
            "file.resolveDirectory",
            json!({"path":game,"view":"host"}),
            false,
        )
        .await
        .unwrap();
    let submitted=source.submit("file.cloneDirectory.export.submit",&Value::Null,json!({
        "nodeId":NODE,"generation":bound["binding"]["generation"],"source":game,"sourceView":"host","expectedSourceProof":bound["binding"]["proof"]
    })).await;
    let receipt = source
        .call("file.cloneDirectory.export", submitted, true)
        .await
        .unwrap();
    let size = receipt["size"].as_u64().unwrap();
    let open = |stream_id, req: &wire::Request| HostFrame::StreamOpen {
        stream_id,
        method: StreamMethod::FileTransfer,
        payload: serde_json::to_vec(req).unwrap(),
    };
    write_frame(
        &mut source.input,
        &open(
            1,
            &wire::Request::Create {
                direction: wire::Direction::Download,
                path: receipt["transferPath"].as_str().unwrap().into(),
                overwrite: false,
                max_bytes_per_second: None,
            },
        ),
    )
    .await
    .unwrap();
    write_frame(&mut source.input, &HostFrame::StreamPoll { stream_id: 1 })
        .await
        .unwrap();
    let WorkerFrame::StreamEvent { payload, .. } = source.receive().await else {
        panic!("缺少下载票据")
    };
    let grant: wire::Grant = serde_json::from_slice(&payload).unwrap();
    assert!(matches!(
        source.receive().await,
        WorkerFrame::StreamClosed { error: None, .. }
    ));
    let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let path = format!("/gsm/file-transfer/{}/{}", grant.id, grant.ticket);
    let url = format!("http://{}{path}", socket.local_addr().unwrap());
    let caps = target
        .call("file.directoryCapabilities", json!({}), false)
        .await
        .unwrap();
    let cloned = dest.path().join("new");
    let task=target.submit("file.cloneDirectory.import.submit",&Value::Null,json!({
        "nodeId":other,"sourceNodeId":NODE,"generation":caps["generation"],"target":cloned,"targetView":"host","url":url,"size":size as f64,"sha256":receipt["sha256"]
    })).await;
    assert!(!task.to_string().contains(&grant.ticket) && task.get("url").is_none());
    assert!(task["inputRef"].is_string() && task["parentProof"].is_object());
    let serve = async {
        let (mut peer, _) = socket.accept().await.unwrap();
        let mut req = vec![];
        while !req.ends_with(b"\r\n\r\n") {
            req.push(peer.read_u8().await.unwrap());
        }
        assert!(
            String::from_utf8(req)
                .unwrap()
                .starts_with(&format!("GET {path} HTTP/1.1"))
        );
        write_frame(
            &mut source.input,
            &open(
                2,
                &wire::Request::Begin {
                    id: grant.id,
                    ticket: grant.ticket,
                    direction: wire::Direction::Download,
                    content_length: None,
                },
            ),
        )
        .await
        .unwrap();
        let mut remaining = size;
        let mut first = true;
        while remaining > 0 {
            write_frame(&mut source.input, &HostFrame::StreamPoll { stream_id: 2 })
                .await
                .unwrap();
            let WorkerFrame::StreamEvent { payload, .. } = source.receive().await else {
                panic!("传输提前结束")
            };
            if first {
                let opened: wire::Opened = serde_json::from_slice(&payload).unwrap();
                assert_eq!(opened.size, Some(size));
                peer.write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {size}\r\nConnection: close\r\n\r\n"
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();
                first = false;
            } else {
                remaining -= payload.len() as u64;
                peer.write_all(&payload).await.unwrap();
            }
        }
        assert!(matches!(
            source.receive().await,
            WorkerFrame::StreamClosed { error: None, .. }
        ));
    };
    let (served, out) = tokio::join!(
        tokio::time::timeout(Duration::from_secs(12), serve),
        target.call("file.cloneDirectory.import", task, true)
    );
    served.unwrap();
    let out = out.unwrap();
    assert_eq!(out["sourceNodeId"], NODE);
    assert_eq!(out["nodeId"], other);
    assert_eq!(std::fs::read(cloned.join("map")).unwrap(), b"abc");
    source.close().await;
    target.close().await;
}

#[tokio::test]
async fn file_contract_and_archives_use_the_worker_path() {
    let temp = tempfile::tempdir().unwrap();
    let data = temp.path().join("data");
    let source = data.join("source");
    let empty = source.join("empty");
    let file = source.join("地图.txt");
    let state = temp.path().join("state");
    std::fs::create_dir_all(&empty).unwrap();
    std::fs::create_dir(&state).unwrap();
    let mut w = Worker::new(&state).await;

    let fresh = data.join("instance");
    let proof = w
        .call(
            "file.createBoundDirectory",
            json!({"path":fresh,"view":"host"}),
            false,
        )
        .await
        .unwrap();
    assert_eq!(proof["nodeId"], NODE);
    assert_eq!(proof["binding"]["canRemove"], true);
    assert!(
        w.call(
            "file.createBoundDirectory",
            json!({"path":fresh,"view":"host"}),
            false
        )
        .await
        .is_err()
    );
    std::fs::write(fresh.join("world"), "owned").unwrap();
    let remove = |node: &str| json!({"nodeId":node,"expected":proof["binding"],"confirm":true});
    assert!(
        w.call(
            "file.removeBoundDirectory",
            remove("deadbeef-1111-4444-aaaa-bbbbbbbbbbbb"),
            true
        )
        .await
        .is_err()
    );
    assert!(fresh.join("world").exists());
    let receipt = w
        .call("file.removeBoundDirectory", remove(NODE), true)
        .await
        .unwrap();
    assert_eq!(receipt["removed"], 2);
    assert!(!fresh.exists());

    w.call("file.create", json!({"path":file,"kind":"file"}), false)
        .await
        .unwrap();
    let rev = w
        .call("file.readText", json!({"path":file}), false)
        .await
        .unwrap()["revision"]
        .clone();
    w.call(
        "file.writeText",
        json!({"path":file,"text":"内容","revision":rev}),
        false,
    )
    .await
    .unwrap();
    assert!(
        w.call(
            "file.writeText",
            json!({"path":file,"text":"lost","revision":rev}),
            false
        )
        .await
        .is_err()
    );
    assert_eq!(
        w.call("file.readText", json!({"path":file}), false)
            .await
            .unwrap()["text"],
        "内容"
    );
    let page = w
        .call("file.list", json!({"path":source,"limit":1}), false)
        .await
        .unwrap();
    let generation = page["generation"].clone();
    assert_eq!(page["entries"].as_array().unwrap().len(), 1);
    let next = w
        .call(
            "file.list",
            json!({"path":source,"limit":1,"cursor":page["nextCursor"]}),
            false,
        )
        .await
        .unwrap();
    assert_eq!(next["entries"][0]["name"], "地图.txt");

    let copy = data.join("copied");
    assert!(
        w.call(
            "file.copy",
            json!({"source":source,"target":copy,"generation":"retired"}),
            true
        )
        .await
        .is_err()
    );
    w.call(
        "file.copy",
        json!({"source":source,"target":copy,"generation":generation}),
        true,
    )
    .await
    .unwrap();
    assert_eq!(
        std::fs::read_to_string(copy.join("地图.txt")).unwrap(),
        "内容"
    );
    assert!(copy.join("empty").is_dir());

    for format in ["zip", "7z", "tar", "tar.gz"] {
        let archive = data.join(format!("archive.{format}"));
        w.call(
            "file.archive.create",
            json!({"source":source,"target":archive,"format":format,"generation":generation}),
            true,
        )
        .await
        .unwrap();
        let new = data.join(format!("new-{format}"));
        w.call(
            "file.archive.extract",
            json!({"source":archive,"target":new,"generation":generation}),
            true,
        )
        .await
        .unwrap();
        assert_eq!(
            std::fs::read_to_string(new.join("地图.txt")).unwrap(),
            "内容"
        );
        assert!(new.join("empty").is_dir());
        let existing = data.join(format!("existing-{format}"));
        std::fs::create_dir(&existing).unwrap();
        std::fs::write(existing.join("unrelated.txt"), "keep").unwrap();
        w.call(
            "file.archive.extract",
            json!({"source":archive,"target":existing,"generation":generation}),
            true,
        )
        .await
        .unwrap();
        assert_eq!(
            std::fs::read_to_string(existing.join("地图.txt")).unwrap(),
            "内容"
        );
        assert_eq!(
            std::fs::read_to_string(existing.join("unrelated.txt")).unwrap(),
            "keep"
        );
        assert!(
            w.call(
                "file.archive.extract",
                json!({"source":archive,"target":existing,"generation":generation}),
                true
            )
            .await
            .is_err()
        );
    }
    w.close().await;
}

#[tokio::test]
async fn instance_worker_actions_scope_cursor_and_derive_archive_targets() {
    let temp = tempfile::tempdir().unwrap();
    let game = temp.path().join("instance");
    let src = game.join("source/files");
    let state = temp.path().join("state");
    std::fs::create_dir_all(&src).unwrap();
    std::fs::create_dir(&state).unwrap();
    std::fs::write(src.join("data.txt"), "original").unwrap();
    std::fs::write(game.join("test.txt"), "text").unwrap();
    let mut w = Worker::new(&state).await;
    let caps = w
        .call("file.instanceCapabilities", json!({}), false)
        .await
        .unwrap();
    assert_eq!(caps["nodeId"], NODE);
    assert_eq!(caps["version"], 1);
    assert_eq!(caps["batchVersion"], 1);
    assert_eq!(caps["os"], "windows");
    let saves = w
        .call("file.instanceSaveCapabilities", json!({}), false)
        .await
        .unwrap();
    assert_eq!(saves["version"], 1);
    assert_eq!(saves["directoryBackupVersion"], 1);
    assert_eq!(saves["limits"]["maxDirectories"], 64);
    assert_eq!(saves["linuxIdentityPublish"], false);
    let resolved = w
        .call(
            "file.resolveDirectory",
            json!({"path":game,"view":"host"}),
            false,
        )
        .await
        .unwrap();
    let scope = &resolved["binding"];
    assert_eq!(resolved["canonicalHostPath"], scope["hostPath"]);
    assert_eq!(caps["generation"], scope["generation"]);
    let inspection = w
        .call(
            "file.instanceSave",
            json!({"scope":scope,"operation":"inspect","edition":"java","layoutHint":"single",
                "includeItems":true,"itemsLimit":1.0}),
            false,
        )
        .await
        .unwrap();
    assert_eq!(inspection["itemsScanned"], true);
    assert_eq!(inspection["library"]["exists"], false);
    assert!(!game.join(".gsm-mc-saves").exists());
    let list = w
        .call(
            "file.instance",
            json!({"scope":scope,"operation":"list","path":"","limit":1}),
            false,
        )
        .await
        .unwrap();
    assert_eq!(list["entries"][0]["path"], "source");
    let cursor = list["nextCursor"].as_str().unwrap();
    use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
    let decoded: Value = serde_json::from_slice(&URL_SAFE_NO_PAD.decode(cursor).unwrap()).unwrap();
    assert_eq!(decoded["path"], "");
    assert_ne!(decoded["generation"], scope["generation"]);
    let next = w
        .call(
            "file.instance",
            json!({"scope":scope,"operation":"list","path":"","limit":1,"cursor":cursor}),
            false,
        )
        .await
        .unwrap();
    assert_eq!(next["entries"][0]["path"], "test.txt");
    let content = w
        .call(
            "file.instance",
            json!({"scope":scope,"operation":"readText","path":"test.txt"}),
            false,
        )
        .await
        .unwrap();
    assert_eq!(content["text"], "text");
    let updated = w.call("file.instance", json!({"scope":scope,"operation":"writeText","path":"test.txt","text":"edited","revision":content["revision"]}), false).await.unwrap();
    assert_ne!(updated["revision"], content["revision"]);
    let original: gsm_file_access::DirectoryBinding =
        serde_json::from_value(scope.clone()).unwrap();
    let access = gsm_file_access::Access::from_env()
        .unwrap()
        .instance(&original)
        .unwrap();
    let source = access.stat("source", &original.generation).unwrap();
    w.call("file.instance.task", json!({"scope":scope,"operation":"archive","path":"source","target":"packed.zip","format":"zip","sourceIdentity":source.identity}), true).await.unwrap();
    let archive = access.stat("packed.zip", &original.generation).unwrap();
    w.call("file.instance.task", json!({"scope":scope,"operation":"extract","path":"packed.zip","target":"new","sourceIdentity":archive.identity}), true).await.unwrap();
    assert_eq!(
        std::fs::read(game.join("new/files/data.txt")).unwrap(),
        b"original"
    );
    std::fs::write(game.join("new/files/data.txt"), "keep").unwrap();
    assert!(w.call("file.instance.task", json!({"scope":scope,"operation":"extract","path":"packed.zip","target":"new","sourceIdentity":archive.identity}), true).await.is_err());
    assert_eq!(
        std::fs::read(game.join("new/files/data.txt")).unwrap(),
        b"keep"
    );
    w.call("file.instance.task", json!({"scope":scope,"operation":"extract","path":"packed.zip","target":"","sourceIdentity":archive.identity}), true).await.unwrap();
    assert_eq!(
        std::fs::read(game.join("files/data.txt")).unwrap(),
        b"original"
    );
    w.close().await;
}

fn decision(conflict: &Value, action: &str) -> Value {
    json!({"index":conflict["index"].as_f64(), "path":conflict["path"], "revision":conflict["revision"], "action":action})
}

#[tokio::test]
async fn batch_keeps_sources_and_revalidates_conflicts_per_item() {
    use std::fs;
    let temp = tempfile::tempdir().unwrap();
    let game = temp.path().join("game");
    fs::create_dir_all(game.join("out/dir")).unwrap();
    fs::create_dir_all(game.join("dir")).unwrap();
    for name in ["a", "b", "c", "d", "e", "dir/child"] {
        fs::write(game.join(name), name).unwrap();
    }
    for name in ["out/a", "out/b", "out/d"] {
        fs::write(game.join(name), "old").unwrap();
    }
    let mut w = Worker::new(temp.path()).await;
    let scope = &w
        .call(
            "file.resolveDirectory",
            json!({"path":game,"view":"host"}),
            false,
        )
        .await
        .unwrap()["binding"];
    let items = ["a", "b", "dir", "c", "d", "e"]
        .map(|path| json!({"path":path,"target":format!("out/{path}")}));
    let preview = w
        .batch(scope, json!({"action":"move","preview":true,"items":items}))
        .await;
    assert_eq!(preview["results"], json!([]));
    let conflicts = preview["conflicts"].as_array().unwrap();
    assert_eq!(conflicts.len(), 4);
    assert_eq!(conflicts[2]["canReplace"], false);
    assert_eq!(fs::read(game.join("out/a")).unwrap(), b"old");
    assert!(!game.join("out/c").exists());
    fs::write(game.join("out/d"), "changed").unwrap();
    fs::write(game.join("out/e"), "new conflict").unwrap();
    let decisions = conflicts
        .iter()
        .map(|c| decision(c, if c["index"] == 1 { "skip" } else { "replace" }))
        .collect::<Vec<_>>();
    let result = w
        .batch(
            scope,
            json!({"action":"move","items":items,"decisions":decisions}),
        )
        .await;
    let statuses = result["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v["status"].as_str().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(
        statuses,
        [
            "completed",
            "skipped",
            "failed",
            "completed",
            "failed",
            "failed"
        ],
        "{result}"
    );
    assert_eq!(fs::read(game.join("out/a")).unwrap(), b"a");
    assert_eq!(fs::read(game.join("out/b")).unwrap(), b"old");
    assert_eq!(fs::read(game.join("out/d")).unwrap(), b"changed");
    assert_eq!(fs::read(game.join("out/e")).unwrap(), b"new conflict");
    for name in ["b", "d", "e", "dir/child"] {
        assert!(game.join(name).exists());
    }
    assert!(!game.join("a").exists());
    let result = w.batch(scope, json!({"action":"copy","items":[items[1],{"path":"dir","target":"new"}],"decisions":[{"index":0.0,"path":"out/b","revision":conflicts[1]["revision"],"action":"replace"}]})).await;
    assert_eq!(result["results"][0]["status"], "completed", "{result}");
    assert_eq!(fs::read(game.join("out/b")).unwrap(), b"b");
    assert!(game.join("new/child").exists());
    let queued = w.submit_batch(scope, json!({"action":"delete","items":[{"path":"b","kind":"file"},{"path":"new","kind":"directory"}]})).await;
    fs::write(game.join("b"), "modified").unwrap();
    let result = w.call("file.instance.task", queued, true).await.unwrap();
    assert_eq!(result["results"][0]["status"], "failed");
    assert_eq!(result["results"][1]["status"], "completed");
    assert!(game.join("b").exists() && !game.join("new").exists());
    w.close().await;
}

#[tokio::test]
async fn directory_backup_journal_is_reachable_after_worker_restart() {
    use uuid::Uuid;
    let temp = tempfile::tempdir().unwrap();
    let game = temp.path().join("game");
    std::fs::create_dir_all(game.join("data/player")).unwrap();
    let mut w = Worker::new(temp.path()).await;
    let scope = &w
        .call(
            "file.resolveDirectory",
            json!({"path":game,"view":"host"}),
            false,
        )
        .await
        .unwrap()["binding"];
    let id = Uuid::new_v4();
    let op = Uuid::new_v4();
    let save = Uuid::new_v4();
    let mut input = json!({"operation":"pack","edition":"directories","layoutHint":"directories",
        "instanceId":id,"libraryId":id,"saveId":save,"requestId":op,"opId":op,"source":"manual",
        "mode":"backup","backupDirectories":["data/player"]});
    let queued = w.submit("file.instanceSave", scope, input.clone()).await;
    input["scope"] = scope.clone();
    assert_eq!(queued, input);
    let original = w
        .call("file.instanceSave.task", queued, true)
        .await
        .unwrap();
    w.close().await;
    let mut w = Worker::new(temp.path()).await;
    let check = json!({"operation":"recover","edition":"directories","layoutHint":"directories",
        "instanceId":id,"libraryId":id,"requestId":Uuid::new_v4(),"opId":Uuid::new_v4(),"targetOpId":op,"action":"recheck"});
    let queued = w.submit("file.instanceSave", scope, check).await;
    assert_eq!(
        w.call("file.instanceSave.task", queued, true)
            .await
            .unwrap(),
        original
    );
    let view = w.call("file.instanceSave",json!({"scope":scope,"operation":"inspect","edition":"directories","layoutHint":"directories","instanceId":id,"saveId":save}),false).await.unwrap();
    assert_eq!(view["items"][0]["sha256"], original["sha256"]);
    w.close().await;
}

#[tokio::test]
async fn managed_backup_root_rejects_file_operations_and_archive_merge() {
    use std::fs;
    let temp = tempfile::tempdir().unwrap();
    let game = temp.path().join("game");
    let library = ".gsm-game-backups";
    fs::create_dir_all(game.join("src").join(library)).unwrap();
    fs::write(game.join("src").join(library).join("file"), "overwrite").unwrap();
    fs::create_dir(game.join(library)).unwrap();
    fs::write(game.join(library).join("file"), "keep").unwrap();
    let mut w = Worker::new(temp.path()).await;
    let scope = &w
        .call(
            "file.resolveDirectory",
            json!({"path":game,"view":"host"}),
            false,
        )
        .await
        .unwrap()["binding"];
    for mut input in [
        json!({"operation":"delete","path":library}),
        json!({"operation":"move","path":library,"target":"other"}),
        json!({"operation":"readText","path":"src/.gsm-game-backups/file"}),
        json!({"operation":"move","path":"src","target":".GSM-GAME-BACKUPS/new"}),
        json!({"operation":"batch","action":"copy","items":[{"path":"src","target":".gsm-game-backups/copy"}]}),
    ] {
        input["scope"] = scope.clone();
        let (_, reason) = w.call("file.instance", input, false).await.unwrap_err();
        assert!(reason.contains("备份库"), "{reason}");
    }
    // 8.3 名称由当前卷决定；不修改系统短文件名策略。
    let output = std::process::Command::new("cmd.exe")
        .current_dir(game.join("src"))
        .args(["/D", "/C", "for %i in (.gsm-game-backups) do @echo %~snxi"])
        .output()
        .unwrap();
    let short = String::from_utf8(output.stdout).unwrap();
    let short = short.trim();
    assert!(output.status.success() && !short.is_empty());
    if !short.eq_ignore_ascii_case(library) {
        assert_eq!(
            fs::read(game.join("src").join(short).join("file")).unwrap(),
            b"overwrite"
        );
        let (_, reason) = w
            .call(
                "file.instance",
                json!({"operation":"readText","scope":scope,"path":format!("src/{short}/file")}),
                false,
            )
            .await
            .unwrap_err();
        assert!(reason.contains("别名或短路径"), "{reason}");
        eprintln!("已核对 NTFS 实际短名 {short}");
    }
    for action in ["move", "copy", "archive", "delete"] {
        let mut item = json!({"path":"src"});
        if action != "delete" {
            item["target"] = json!("target.zip");
        }
        let result = w
            .batch(scope, json!({"action":action,"items":[item]}))
            .await;
        assert!(result.to_string().contains("备份库"), "{result}");
        assert!(!game.join("target.zip").exists());
        assert!(game.join("src").join(library).exists());
    }
    let request = json!({"operation":"move","path":"src","target":"moved"});
    let queued = w.submit("file.instance", scope, request.clone()).await;
    let (_, reason) = w
        .call("file.instance.task", queued, true)
        .await
        .unwrap_err();
    assert!(reason.contains("备份库"), "{reason}");
    fs::rename(
        game.join("src").join(library),
        game.join("src/.gsm-game-backups-old"),
    )
    .unwrap();
    let queued = w.submit("file.instance", scope, request).await;
    w.call("file.instance.task", queued, true).await.unwrap();
    assert!(game.join("moved/.gsm-game-backups-old/file").exists());
    let moved = w.call("file.instance",json!({"operation":"move","scope":scope,"path":"moved/.gsm-game-backups-old/file","target":"ordinary"}),false).await.unwrap();
    assert_eq!(moved, json!({}));
    assert_eq!(fs::read(game.join("ordinary")).unwrap(), b"overwrite");
    let mut zip = zip::ZipWriter::new(fs::File::create(game.join("pkg.zip")).unwrap());
    zip.start_file(
        "moved/.gsm-game-backups/file",
        zip::write::SimpleFileOptions::default(),
    )
    .unwrap();
    zip.finish().unwrap();
    let result = w
        .batch(
            scope,
            json!({"action":"extract","items":[{"path":"pkg.zip","target":""}]}),
        )
        .await;
    assert_eq!(result["results"][0]["status"], "failed", "{result}");
    assert!(result.to_string().contains("备份库"), "{result}");
    assert_eq!(fs::read(game.join(library).join("file")).unwrap(), b"keep");
    w.close().await;
}

#[tokio::test]
async fn extract_merges_nested_files_and_upload_creates_only_directories() {
    use std::fs;
    let temp = tempfile::tempdir().unwrap();
    let game = temp.path().join("game");
    for dir in [
        "src/dir",
        "src/missing",
        "src/blocked",
        "dir",
        "src/empty",
        "src/dir/empty",
        "dir/empty",
    ] {
        fs::create_dir_all(game.join(dir)).unwrap();
    }
    for file in ["src/dir/a", "src/dir/b", "src/missing/c", "src/blocked/d"] {
        fs::write(game.join(file), "fresh").unwrap();
    }
    for file in ["dir/a", "dir/b", "dir/other", "blocked"] {
        fs::write(game.join(file), "keep").unwrap();
    }
    let mut w = Worker::new(temp.path()).await;
    let scope = &w
        .call(
            "file.resolveDirectory",
            json!({"path":game,"view":"host"}),
            false,
        )
        .await
        .unwrap()["binding"];
    let packed = w
        .batch(
            scope,
            json!({"action":"archive","items":[{"path":"src","target":"pkg.zip"}]}),
        )
        .await;
    assert_eq!(packed["results"][0]["status"], "completed", "{packed}");
    let items = json!([{"path":"pkg.zip","target":""}]);
    let preview = w
        .batch(
            scope,
            json!({"action":"extract","items":items,"preview":true}),
        )
        .await;
    let conflicts = preview["conflicts"].as_array().unwrap();
    assert_eq!(conflicts.len(), 3, "{preview}");
    assert_eq!(conflicts[0]["path"], "blocked");
    assert_eq!(conflicts[0]["canReplace"], false);
    assert_eq!(conflicts[1]["path"], "dir/a");
    let result = w
        .batch(scope, json!({"action":"extract","items":items}))
        .await;
    assert_eq!(result["results"][0]["status"], "failed");
    assert!(!game.join("missing").exists());
    let decisions = conflicts
        .iter()
        .map(|c| {
            decision(
                c,
                if c["path"] == "dir/a" {
                    "replace"
                } else {
                    "skip"
                },
            )
        })
        .collect::<Vec<_>>();
    let result = w
        .batch(
            scope,
            json!({"action":"extract","items":items,"decisions":decisions}),
        )
        .await;
    assert_eq!(result["results"][0]["status"], "completed", "{result}");
    assert_eq!(fs::read(game.join("dir/a")).unwrap(), b"fresh");
    assert_eq!(fs::read(game.join("missing/c")).unwrap(), b"fresh");
    assert!(game.join("empty").is_dir() && game.join("dir/empty").is_dir());
    for file in ["dir/b", "dir/other", "blocked"] {
        assert_eq!(fs::read(game.join(file)).unwrap(), b"keep");
    }
    assert!(game.join("pkg.zip").exists());
    let stale = w
        .batch(
            scope,
            json!({"action":"extract","items":items,"decisions":decisions}),
        )
        .await;
    assert_eq!(stale["results"][0]["status"], "failed", "{stale}");
    assert_eq!(fs::read(game.join("dir/a")).unwrap(), b"fresh");
    let items = json!([{"path":"folder/child","kind":"directory"},{"path":"folder","kind":"directory"},{"path":"dir","kind":"directory"}]);
    let upload = w.batch(scope, json!({"action":"upload","preview":true,"items":[items[0],items[2],{"path":"blocked/d","kind":"file"},{"path":"dir/a","kind":"file"}]})).await;
    assert_eq!(upload["conflicts"][0]["path"], "blocked");
    assert_eq!(upload["conflicts"][0]["canReplace"], false);
    assert_eq!(upload["conflicts"][1]["canReplace"], true);
    assert!(!game.join("folder").exists());
    let created = w
        .batch(scope, json!({"action":"upload","items":items}))
        .await;
    assert_eq!(created["results"][0]["status"], "completed", "{created}");
    assert!(game.join("folder/child").is_dir());
    assert!(w.call("file.instance", json!({"operation":"batch","scope":scope,"action":"upload","items":[{"path":"dir/a","kind":"file"}]}), false).await.is_err());
    w.close().await;
}

#[tokio::test]
async fn batch_rejects_archive_aliases_and_excess_conflicts_before_any_publication() {
    use std::{fs, io::Write};
    let temp = tempfile::tempdir().unwrap();
    let game = temp.path().join("game");
    fs::create_dir_all(game.join("dest")).unwrap();
    let zip = |name: &str, paths: &[String]| {
        let mut stream = zip::ZipWriter::new(fs::File::create(game.join(name)).unwrap());
        for path in paths {
            stream
                .start_file(path, zip::write::SimpleFileOptions::default())
                .unwrap();
            stream.write_all(b"test").unwrap();
        }
        stream.finish().unwrap();
    };
    zip("dest/pack.zip", &["new.txt".into(), "PACK.ZIP".into()]);
    zip("normal.zip", &["new.txt".into()]);
    let before = fs::read(game.join("dest/pack.zip")).unwrap();
    let mut w = Worker::new(temp.path()).await;
    let scope = &w
        .call(
            "file.resolveDirectory",
            json!({"path":game,"view":"host"}),
            false,
        )
        .await
        .unwrap()["binding"];
    let bad = w
        .batch(
            scope,
            json!({"action":"extract","items":[{"path":"dest/pack.zip","target":"dest"}]}),
        )
        .await;
    assert_eq!(bad["results"][0]["status"], "failed", "{bad}");
    assert_eq!(bad["conflicts"], json!([]));
    assert_eq!(fs::read(game.join("dest/pack.zip")).unwrap(), before);
    assert!(!game.join("dest/new.txt").exists());
    // 模拟正文传输损坏：清单可读，但正式校验不能将正常的前一条发布到已有目录。
    zip("damaged.zip", &["one".into(), "two".into()]);
    let source = game.join("damaged.zip");
    let mut data = fs::read(&source).unwrap();
    let mut archive = zip::ZipArchive::new(std::io::Cursor::new(&data)).unwrap();
    let offset = archive.by_index(1).unwrap().data_start().unwrap();
    drop(archive);
    data[offset as usize] ^= 1;
    fs::write(&source, data).unwrap();
    for preview in [true, false] {
        let result = w.batch(scope, json!({"action":"extract","preview":preview,"items":[{"path":"damaged.zip","target":"dest"}]})).await;
        if preview {
            assert_eq!(result["results"], json!([]), "{result}");
        } else {
            assert_eq!(result["results"][0]["status"], "failed", "{result}");
        }
        assert!(!game.join("dest/one").exists() && !game.join("dest/two").exists());
    }
    let names: Vec<_> = (0..129).map(|i| format!("file-{i}")).collect();
    for path in &names {
        fs::write(game.join("dest").join(path), "keep").unwrap();
    }
    zip("many.zip", &names);
    let result = w.batch(scope, json!({"action":"extract","items":[{"path":"normal.zip","target":""},{"path":"many.zip","target":"dest"}]})).await;
    assert!(
        result["results"]
            .as_array()
            .unwrap()
            .iter()
            .all(|v| v["status"] == "failed"
                && v["message"].as_str().unwrap().starts_with("冲突超限")),
        "{result}"
    );
    assert!(!game.join("new.txt").exists());
    let item = json!({"path":"normal.zip","target":"test.zip"});
    for invalid in [json!(-1), json!(1), json!(0.5), json!("0")] {
        assert!(w.call("file.instance", json!({"operation":"batch","scope":scope,"action":"copy","items":[item],"decisions":[{"index":invalid,"path":"test.zip","revision":"r","action":"replace"}]}), false).await.is_err());
    }
    let too_many = vec![item; 65];
    assert!(
        w.call(
            "file.instance",
            json!({"operation":"batch","scope":scope,"action":"copy","items":too_many}),
            false
        )
        .await
        .is_err()
    );
    w.close().await;
}
