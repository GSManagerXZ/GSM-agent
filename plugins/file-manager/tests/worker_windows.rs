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
        std::fs::write(
            state.join("node-identity.json"),
            json!({"nodeId":NODE}).to_string(),
        )
        .unwrap();
        let mut child = Command::new(env!("CARGO_BIN_EXE_gsm-plugin-file-manager"))
            .env("GSM_NODE_STATE_DIRECTORY", state)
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
        tokio::time::timeout(Duration::from_secs(12), read_frame(&mut self.output))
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
                task_generation: None,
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
    assert_eq!(caps["os"], "windows");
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
