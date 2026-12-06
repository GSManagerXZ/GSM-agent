use super::*;
use serde_json::json;
use std::{fs, path::PathBuf, sync::Mutex};
use tokio::{
    io::DuplexStream,
    sync::{Notify, mpsc},
    task::JoinHandle,
    time::{Duration, timeout},
};

const DEADLINE: Duration = Duration::from_secs(5);

#[derive(Deserialize, Serialize)]
struct Settings {
    label: String,
}

fn plugin_config() -> PluginConfig<Settings> {
    PluginConfig::new(Settings {
        label: "default".into(),
    })
}

fn validate(value: &Settings) -> Result<()> {
    anyhow::ensure!(!value.label.starts_with("secret"), "{}", value.label);
    Ok(())
}

struct Worker {
    host: mpsc::Sender<Result<HostFrame>>,
    replies: DuplexStream,
    work: JoinHandle<Result<()>>,
}

impl Worker {
    async fn start(hooks: Hooks, config: PluginConfig<Settings>, protocol: u32) -> Result<Self> {
        let (host, reader) = mpsc::channel(8);
        let (writer, replies) = tokio::io::duplex(1024);
        let work = tokio::spawn(serve_frames(
            reader,
            writer,
            "demo",
            "1.0.0",
            vec![],
            None,
            None,
            move |_, _| {
                let settings = config.current();
                async move { Ok(Object::from_iter([("label".into(), json!(settings.label))])) }
            },
            hooks,
        ));
        let worker = Self {
            host,
            replies,
            work,
        };
        worker
            .send(HostFrame::Hello {
                ipc_major: IPC_MAJOR,
                task_protocol: 0,
                stream_protocol: 0,
                reload_protocol: protocol,
                bridge_protocol: 0,
                task_progress_protocol: 0,
                task_cancel_protocol: 0,
            })
            .await?;
        Ok(worker)
    }

    async fn send(&self, frame: HostFrame) -> Result<()> {
        self.host.send(Ok(frame)).await?;
        Ok(())
    }

    async fn recv(&mut self) -> Result<WorkerFrame> {
        timeout(DEADLINE, read_frame(&mut self.replies))
            .await??
            .context("unexpected EOF")
    }

    async fn call(&mut self, sequence: u64, label: &str) -> Result<()> {
        self.send(HostFrame::Call {
            sequence,
            request_id: "fixture".into(),
            action: "identity".into(),
            input: Object::new(),
            task_id: None,
            task_generation: None,
        })
        .await?;
        assert!(
            matches!(self.recv().await?, WorkerFrame::Result { sequence: got, output, .. } if got == sequence && output.get("label") == Some(&json!(label)))
        );
        Ok(())
    }

    async fn shutdown(self) -> Result<()> {
        self.send(HostFrame::Shutdown).await?;
        timeout(DEADLINE, self.work).await???;
        Ok(())
    }
}

#[tokio::test]
async fn explicit_reload_publishes_after_callback_and_preserves_old_on_failure() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("config").join("settings.json");
    let config = plugin_config();
    let (started, resume) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    let (started_hook, resume_hook) = (started.clone(), resume.clone());
    let old_during_hook = config.clone();
    let callback_labels = Arc::new(Mutex::new(Vec::new()));
    let seen = callback_labels.clone();
    let hooks = config::fixture(
        config.clone(),
        validate,
        path.clone(),
        Some(move |old: Arc<Settings>, new: Arc<Settings>| {
            let (seen, started, resume, live) = (
                seen.clone(),
                started_hook.clone(),
                resume_hook.clone(),
                old_during_hook.clone(),
            );
            async move {
                assert!(Arc::ptr_eq(&old, &live.current()));
                seen.lock()
                    .unwrap()
                    .push((old.label.clone(), new.label.clone()));
                if new.label == "first" {
                    started.notify_one();
                    resume.notified().await;
                }
                anyhow::ensure!(new.label != "reject", "internal-secret-from-callback");
                Ok(())
            }
        }),
    );
    let mut worker = Worker::start(hooks, config.clone(), RELOAD_PROTOCOL).await?;
    assert!(matches!(
        worker.recv().await?,
        WorkerFrame::Ready {
            has_config: true,
            reload_protocol: RELOAD_PROTOCOL,
            ..
        }
    ));
    assert_eq!(
        serde_json::from_slice::<Settings>(&fs::read(&path)?)?.label,
        "default"
    );
    let held = config.current();

    fs::write(&path, br#"{"label":"first"}"#)?;
    worker.call(1, "default").await?;
    worker.send(HostFrame::Reload { sequence: 2 }).await?;
    timeout(DEADLINE, started.notified()).await?;
    worker.call(2, "default").await?;
    worker.send(HostFrame::Reload { sequence: 3 }).await?;
    assert!(matches!(
        worker.recv().await?,
        WorkerFrame::Reloaded {
            sequence: 3,
            error: Some(_)
        }
    ));
    resume.notify_one();
    assert!(matches!(
        worker.recv().await?,
        WorkerFrame::Reloaded {
            sequence: 2,
            error: None
        }
    ));
    assert_eq!(held.label, "default");
    worker.call(3, "first").await?;

    for (sequence, bytes, diagnostic) in [
        (4, br#"{"label":"secret-from-validator"}"#.to_vec(), "校验"),
        (5, br#"{"label":{"secret-from-json":1}}"#.to_vec(), "JSON"),
        (6, br#"{"label":"reject"}"#.to_vec(), "回调"),
        (7, vec![b'x'; MAX_CONFIG_BYTES + 1], "256 KiB"),
        (8, vec![0xff], "UTF-8"),
    ] {
        fs::write(&path, bytes)?;
        worker.send(HostFrame::Reload { sequence }).await?;
        let WorkerFrame::Reloaded {
            sequence: got,
            error: Some(error),
        } = worker.recv().await?
        else {
            panic!("expected failure")
        };
        assert_eq!(got, sequence);
        assert!(error.contains(diagnostic) && !error.contains("secret"));
        worker.call(sequence, "first").await?;
    }
    fs::write(&path, br#"{"label":"second"}"#)?;
    worker.send(HostFrame::Reload { sequence: 9 }).await?;
    assert!(matches!(
        worker.recv().await?,
        WorkerFrame::Reloaded {
            sequence: 9,
            error: None
        }
    ));
    worker.call(9, "second").await?;
    let labels = callback_labels.lock().unwrap().clone();
    assert_eq!(
        labels,
        [
            ("default".to_owned(), "first".to_owned()),
            ("first".to_owned(), "reject".to_owned()),
            ("first".to_owned(), "second".to_owned())
        ]
    );
    worker.shutdown().await
}

#[tokio::test]
async fn existing_file_and_legacy_host_keep_startup_compatible() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let path: PathBuf = temp.path().join("settings.json");
    let contents = br#"{ "label": "admin" }"#;
    fs::write(&path, contents)?;
    let config = plugin_config();
    let before_start = config.clone();
    let hooks = config::fixture(
        config.clone(),
        validate,
        path.clone(),
        Some(|_, _| async {
            panic!("legacy host must not run a reload hook");
        }),
    )
    .on_start(move || async move {
        assert_eq!(before_start.current().label, "admin");
        Ok(())
    });
    let mut worker = Worker::start(hooks, config, 0).await?;
    assert!(matches!(
        worker.recv().await?,
        WorkerFrame::Ready {
            reload_protocol: 0,
            has_config: true,
            ..
        }
    ));
    worker.call(1, "admin").await?;
    assert_eq!(fs::read(&path)?, contents);
    worker.shutdown().await
}

#[tokio::test]
async fn reload_timeout_drops_hook_and_new_request_can_succeed() -> Result<()> {
    use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
    let attempts = Arc::new(AtomicUsize::new(0));
    let started = Arc::new(Notify::new());
    let hook_started = started.clone();
    let hooks = Hooks::default().on_reload(move || {
        let attempts = attempts.clone();
        let started = hook_started.clone();
        async move {
            if attempts.fetch_add(1, SeqCst) == 0 {
                started.notify_one();
                std::future::pending::<()>().await;
            }
            Ok(())
        }
    });
    let mut worker = Worker::start(hooks, plugin_config(), RELOAD_PROTOCOL).await?;
    assert!(matches!(
        worker.recv().await?,
        WorkerFrame::Ready {
            reload_protocol: RELOAD_PROTOCOL,
            has_config: false,
            ..
        }
    ));
    worker.send(HostFrame::Reload { sequence: 1 }).await?;
    timeout(DEADLINE, started.notified()).await?;
    worker.call(1, "default").await?;
    assert!(
        matches!(worker.recv().await?, WorkerFrame::Reloaded { sequence: 1, error: Some(error) } if error.contains("超时"))
    );
    worker.send(HostFrame::Reload { sequence: 2 }).await?;
    assert!(matches!(
        worker.recv().await?,
        WorkerFrame::Reloaded {
            sequence: 2,
            error: None
        }
    ));
    worker.shutdown().await
}

#[test]
fn reload_wire_frames_use_dedicated_types() -> Result<()> {
    assert_eq!(
        serde_json::to_value(HostFrame::Reload { sequence: 42 })?,
        json!({"type":"reload","sequence":42})
    );
    assert_eq!(
        serde_json::to_value(WorkerFrame::Reloaded {
            sequence: 42,
            error: None
        })?,
        json!({"type":"reloaded","sequence":42})
    );
    assert!(matches!(
        serde_json::from_value::<WorkerFrame>(json!({"type":"reloaded","sequence":42}))?,
        WorkerFrame::Reloaded {
            sequence: 42,
            error: None
        }
    ));
    Ok(())
}
