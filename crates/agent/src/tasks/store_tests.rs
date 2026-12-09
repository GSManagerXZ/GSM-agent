use super::*;
use serde_json::{Value, json};
use tempfile::TempDir;

fn target(plugin: &str, digest: &str, version: &str, generation: u64, actions: &[&str]) -> Target {
    Target {
        plugin_id: plugin.into(),
        digest: digest.into(),
        version: version.into(),
        generation,
        actions: actions.iter().map(|action| (*action).into()).collect(),
        cooperative_actions: vec![],
    }
}

fn object(value: Value) -> Object {
    value.as_object().unwrap().clone()
}

async fn fixture() -> (TempDir, PathBuf, TaskStore) {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("tasks.sqlite3");
    let store = TaskStore::open(path.clone()).await.unwrap();
    (directory, path, store)
}

fn expect_code<T>(result: StoreResult<T>, expected: TaskErrorCode) -> TaskError {
    let Err(error) = result else {
        panic!("应返回任务错误")
    };
    assert_eq!(error.code, expected, "{error:?}");
    error
}

#[tokio::test]
async fn restart_preserves_only_handed_off_update_and_records_matching_receipt() {
    use crate::package_maintenance::{APPLY, Packages};
    use gsm_release_package::maintenance::{REQUEST_DIRECTORY, REQUEST_FILE, UpdateRequest};
    let (dir, path, store) = fixture().await;
    let sha256 = "1b".repeat(32);
    let update = store
        .submit(
            Packages::target(),
            APPLY.into(),
            "update-1".into(),
            object(json!({"archiveSha256":sha256})),
        )
        .await
        .unwrap();
    assert_eq!(
        store
            .claim(vec![Packages::target()])
            .await
            .unwrap()
            .unwrap()
            .snapshot
            .task_id,
        update.task_id
    );
    let plugin = target("demo.echo", "digest", "1.0", 1, &["hold"]);
    let work = store
        .submit(
            plugin.clone(),
            "hold".into(),
            "normal".into(),
            Object::new(),
        )
        .await
        .unwrap();
    store.claim(vec![plugin]).await.unwrap().unwrap();
    let request_directory = dir.path().join(REQUEST_DIRECTORY);
    std::fs::create_dir(&request_directory).unwrap();
    let request = UpdateRequest {
        task_id: update.task_id.clone(),
        upload_id: "02".repeat(16),
        archive_sha256: sha256.clone(),
        component_ids: vec!["gsm-agent".into()],
        expected_agent_sha256: "ab".repeat(32),
        expected_boot_id: "01".repeat(16),
        file_bundle: None,
    };
    std::fs::write(
        request_directory.join(REQUEST_FILE),
        serde_json::to_vec(&request).unwrap(),
    )
    .unwrap();
    store.close().await.unwrap();
    let store = TaskStore::open(path).await.unwrap();
    assert_eq!(
        store.get(update.task_id.clone(), None).await.unwrap().state,
        TaskState::Running
    );
    assert_eq!(
        store.get(work.task_id.clone(), None).await.unwrap().state,
        TaskState::OutcomeUnknown
    );
    assert!(
        store
            .finish_handoff(
                update.task_id.clone(),
                "f0".repeat(32),
                true,
                Object::new(),
                None
            )
            .await
            .is_err()
    );
    assert!(
        store
            .finish_handoff(work.task_id, sha256.clone(), true, Object::new(), None)
            .await
            .is_err()
    );
    store
        .finish_handoff(
            update.task_id.clone(),
            sha256.clone(),
            false,
            object(json!({"rolledBack":true})),
            Some("候选失败，旧版已恢复".into()),
        )
        .await
        .unwrap();
    store
        .finish_handoff(update.task_id.clone(), sha256, false, Object::new(), None)
        .await
        .unwrap();
    let status = store.get(update.task_id, None).await.unwrap();
    assert_eq!(status.state, TaskState::Failed);
    assert_eq!(status.output.unwrap()["rolledBack"], true);
    store.close().await.unwrap();
}

#[tokio::test]
async fn concurrent_replay_serializes_and_ignores_target_digest() {
    let (_directory, _, store) = fixture().await;
    let old = target("echo", "old", "1.0", 1, &["a"]);
    let new = target("echo", "new", "2.0", 2, &["a"]);
    let input = object(json!({"object": {"x": 1, "y": 2}, "list": [true, false]}));
    assert!(
        store
            .replay("echo", "a", "same", &input)
            .await
            .unwrap()
            .is_none()
    );
    let mut submits = tokio::task::JoinSet::new();
    for _ in 0..64 {
        let clone = store.clone();
        let old = old.clone();
        let input = input.clone();
        submits.spawn(async move {
            clone
                .submit(old, "a".into(), "same".into(), input)
                .await
                .unwrap()
                .task_id
        });
    }
    let task_id = submits.join_next().await.unwrap().unwrap();
    while let Some(result) = submits.join_next().await {
        assert_eq!(result.unwrap(), task_id);
    }
    let reordered = object(json!({"list": [true, false], "object": {"y": 2, "x": 1}}));
    let replay = store
        .submit(new.clone(), "a".into(), "same".into(), reordered.clone())
        .await
        .unwrap();
    assert_eq!(replay.task_id, task_id);
    assert_eq!(replay.plugin_version, "1.0");
    assert_eq!(
        store
            .replay("echo", "a", "same", &reordered)
            .await
            .unwrap()
            .unwrap()
            .task_id,
        task_id
    );
    assert_eq!(
        store
            .get_by_key("echo".into(), "a".into(), "same".into())
            .await
            .unwrap()
            .task_id,
        task_id
    );
    let different = object(json!({"private-content": true}));
    expect_code(
        store
            .submit(new.clone(), "a".into(), "same".into(), different.clone())
            .await,
        TaskErrorCode::Conflict,
    );
    let error = expect_code(
        store.replay("echo", "a", "same", &different).await,
        TaskErrorCode::Conflict,
    );
    assert!(!error.message.contains("private-content"));
    assert!(store.claim(vec![new]).await.unwrap().is_none());
    store.close().await.unwrap();
}

#[tokio::test]
async fn claims_fifo_across_ready_indices_and_preserves_queue_order_on_release() {
    let (_directory, _, store) = fixture().await;
    let unready = target("echo", "old", "1.0", 1, &["a", "legacy"]);
    let current = target("echo", "new", "2.0", 2, &["a"]);
    let other = target("other", "same", "1.0", 1, &["b"]);
    let next = target("echo", "new", "2.0+build", u64::MAX, &["a"]);
    let oldest = store
        .submit(unready.clone(), "a".into(), "r1".into(), Object::new())
        .await
        .unwrap();
    let legacy = store
        .submit(current.clone(), "legacy".into(), "r2".into(), Object::new())
        .await
        .unwrap();
    let ready1 = store
        .submit(
            other.clone(),
            "b".into(),
            "r3".into(),
            object(json!({"n": 1})),
        )
        .await
        .unwrap();
    let ready2 = store
        .submit(current, "a".into(), "r4".into(), Object::new())
        .await
        .unwrap();
    let claim = store
        .claim(vec![next.clone(), other.clone()])
        .await
        .unwrap()
        .unwrap();
    assert_eq!(claim.snapshot.task_id, ready1.task_id);
    assert_eq!(claim.target.plugin_id, "other");
    assert_eq!(claim.input, object(json!({"n": 1})));
    let claim = store.claim(vec![next.clone()]).await.unwrap().unwrap();
    assert_eq!(claim.snapshot.task_id, ready2.task_id);
    assert_eq!(claim.target.generation, u64::MAX);
    assert_eq!(claim.snapshot.generation, Some(u64::MAX));
    assert_eq!(claim.snapshot.plugin_version, "2.0+build");
    store.release(ready2.task_id.clone()).await.unwrap();
    let released = store.get(ready2.task_id.clone(), None).await.unwrap();
    assert!(matches!(released.state, TaskState::Queued));
    assert_eq!(released.generation, None);
    assert_eq!(released.plugin_version, "2.0");
    let newer = store
        .submit(next.clone(), "a".into(), "r5".into(), Object::new())
        .await
        .unwrap();
    assert_ne!(newer.task_id, ready2.task_id);
    assert_eq!(
        store
            .claim(vec![next.clone()])
            .await
            .unwrap()
            .unwrap()
            .snapshot
            .task_id,
        ready2.task_id
    );
    assert_eq!(
        store
            .claim(vec![next])
            .await
            .unwrap()
            .unwrap()
            .snapshot
            .task_id,
        newer.task_id
    );
    let still_queued = store.get(legacy.task_id, None).await.unwrap();
    assert!(matches!(still_queued.state, TaskState::Queued));
    assert_eq!(
        store
            .claim(vec![unready])
            .await
            .unwrap()
            .unwrap()
            .snapshot
            .task_id,
        oldest.task_id
    );
    store.close().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn owner_isolation_and_cancel_claim_race_are_atomic() {
    let (_directory, _, store) = fixture().await;
    let echo = target("echo", "pkg", "1.0", 1, &["a"]);
    let snapshot = store
        .submit(echo.clone(), "a".into(), "r".into(), Object::new())
        .await
        .unwrap();
    let id = snapshot.task_id;
    expect_code(
        store.get(id.clone(), Some("other".into())).await,
        TaskErrorCode::NotFound,
    );
    expect_code(
        store.cancel(id.clone(), Some("other".into())).await,
        TaskErrorCode::NotFound,
    );
    expect_code(
        store
            .finish(id.clone(), TaskState::Succeeded, None, None)
            .await,
        TaskErrorCode::FailedPrecondition,
    );
    let cancelling = {
        let store = store.clone();
        let id = id.clone();
        tokio::spawn(async move { store.cancel(id, Some("echo".into())).await })
    };
    let claiming = {
        let store = store.clone();
        let echo = echo.clone();
        tokio::spawn(async move { store.claim(vec![echo]).await })
    };
    let (cancelled, claimed) = tokio::join!(cancelling, claiming);
    let cancelled = cancelled.unwrap();
    match claimed.unwrap().unwrap() {
        None => {
            let cancelled = cancelled.unwrap();
            assert!(matches!(cancelled.state, TaskState::Cancelled));
            let repeated = store.cancel(id.clone(), Some("echo".into())).await.unwrap();
            assert!(matches!(repeated.state, TaskState::Cancelled));
            assert_eq!(repeated.updated_at_ms, cancelled.updated_at_ms);
        }
        Some(claimed) => {
            assert_eq!(claimed.snapshot.task_id, id);
            expect_code(cancelled, TaskErrorCode::FailedPrecondition);
            expect_code(
                store
                    .finish(id.clone(), TaskState::Cancelled, None, None)
                    .await,
                TaskErrorCode::FailedPrecondition,
            );
            let result = object(json!({"result": "ok"}));
            store
                .finish(id.clone(), TaskState::Succeeded, Some(result.clone()), None)
                .await
                .unwrap();
            let finished = store.get(id.clone(), Some("echo".into())).await.unwrap();
            assert_eq!(finished.output, Some(result));
            assert!(matches!(finished.state, TaskState::Succeeded));
            expect_code(
                store.cancel(id.clone(), None).await,
                TaskErrorCode::FailedPrecondition,
            );
        }
    }
    let cancelled = store
        .submit(echo.clone(), "a".into(), "cancelled".into(), Object::new())
        .await
        .unwrap();
    assert!(matches!(
        store
            .cancel(cancelled.task_id.clone(), None)
            .await
            .unwrap()
            .state,
        TaskState::Cancelled
    ));
    assert!(matches!(
        store.cancel(cancelled.task_id, None).await.unwrap().state,
        TaskState::Cancelled
    ));
    assert!(store.claim(vec![echo]).await.unwrap().is_none());
    store.close().await.unwrap();
}

#[tokio::test]
async fn restart_recovers_running_but_not_queued_and_close_stops_all_clones() {
    let (_directory, path, store) = fixture().await;
    let echo = target("echo", "pkg", "1.0", 7, &["a"]);
    let interrupted = store
        .submit(echo.clone(), "a".into(), "r1".into(), Object::new())
        .await
        .unwrap();
    let queued = store
        .submit(echo.clone(), "a".into(), "r2".into(), Object::new())
        .await
        .unwrap();
    assert_eq!(
        store
            .claim(vec![echo.clone()])
            .await
            .unwrap()
            .unwrap()
            .snapshot
            .task_id,
        interrupted.task_id
    );
    let clone = store.clone();
    store.close().await.unwrap();
    expect_code(
        clone.get(interrupted.task_id.clone(), None).await,
        TaskErrorCode::Unavailable,
    );
    clone.close().await.unwrap();
    let store = TaskStore::open(path).await.unwrap();
    let recovered = store.get(interrupted.task_id, None).await.unwrap();
    assert!(matches!(recovered.state, TaskState::OutcomeUnknown));
    assert_eq!(recovered.generation, Some(7));
    assert!(recovered.error.unwrap().contains("重启"));
    let claim = store.claim(vec![echo.clone()]).await.unwrap().unwrap();
    assert_eq!(claim.snapshot.task_id, queued.task_id);
    assert!(store.claim(vec![echo]).await.unwrap().is_none());
    store.close().await.unwrap();
}

#[tokio::test]
async fn payload_limit_accepts_exact_boundary_and_terminalizes_oversized_output() {
    let (_directory, _, store) = fixture().await;
    let echo = target("echo", "pkg", "1.0", 1, &["a"]);
    let overhead = serde_json::to_vec(&object(json!({"value": ""})))
        .unwrap()
        .len();
    let exact = object(json!({"value": "x".repeat(MAX_TASK_PAYLOAD - overhead)}));
    let oversized = object(json!({"value": "x".repeat(MAX_TASK_PAYLOAD - overhead + 1)}));
    assert!(
        store
            .replay("echo", "a", "sync", &oversized)
            .await
            .unwrap()
            .is_none()
    );
    expect_code(
        store
            .submit(echo.clone(), "a".into(), "r0".into(), oversized.clone())
            .await,
        TaskErrorCode::ResourceExhausted,
    );
    let first = store
        .submit(echo.clone(), "a".into(), "r1".into(), exact.clone())
        .await
        .unwrap();
    let second = store
        .submit(echo.clone(), "a".into(), "r2".into(), Object::new())
        .await
        .unwrap();
    assert_eq!(
        store
            .claim(vec![echo.clone()])
            .await
            .unwrap()
            .unwrap()
            .input,
        exact
    );
    store
        .finish(
            first.task_id.clone(),
            TaskState::Succeeded,
            Some(exact.clone()),
            None,
        )
        .await
        .unwrap();
    let finished = store.get(first.task_id, None).await.unwrap();
    assert!(matches!(finished.state, TaskState::Succeeded));
    assert_eq!(finished.output, Some(exact));
    assert_eq!(
        store
            .claim(vec![echo])
            .await
            .unwrap()
            .unwrap()
            .snapshot
            .task_id,
        second.task_id
    );
    store
        .finish(
            second.task_id.clone(),
            TaskState::Succeeded,
            Some(oversized),
            None,
        )
        .await
        .unwrap();
    let snapshot = store.get(second.task_id, None).await.unwrap();
    assert!(matches!(snapshot.state, TaskState::OutcomeUnknown));
    assert!(snapshot.output.is_none());
    assert_eq!(snapshot.error.as_deref(), Some(OUTPUT_LIMIT_ERROR));
    store.close().await.unwrap();
}

#[tokio::test]
async fn capacity_counts_only_unfinished_tasks_and_permits_replays() {
    let (_directory, _, store) = fixture().await;
    let echo = target("echo", "pkg", "1.0", 1, &["a"]);
    let first = store
        .submit(echo.clone(), "a".into(), "first".into(), Object::new())
        .await
        .unwrap();
    store.claim(vec![echo.clone()]).await.unwrap().unwrap();
    for request in 1..MAX_PENDING_TASKS {
        store
            .submit(echo.clone(), "a".into(), request.to_string(), Object::new())
            .await
            .unwrap();
    }
    expect_code(
        store
            .submit(echo.clone(), "a".into(), "overflow".into(), Object::new())
            .await,
        TaskErrorCode::ResourceExhausted,
    );
    assert_eq!(
        store
            .submit(echo.clone(), "a".into(), "first".into(), Object::new())
            .await
            .unwrap()
            .task_id,
        first.task_id
    );
    store
        .finish(
            first.task_id,
            TaskState::Failed,
            None,
            Some("业务失败".into()),
        )
        .await
        .unwrap();
    store
        .submit(echo, "a".into(), "overflow".into(), Object::new())
        .await
        .unwrap();
    store.close().await.unwrap();
}

#[tokio::test]
async fn rejects_unknown_versions_and_unmarked_nonempty_databases_without_rewriting() {
    let directory = tempfile::tempdir().unwrap();
    let new_version = directory.path().join("future.sqlite3");
    {
        let db = Connection::open(&new_version).unwrap();
        db.pragma_update(None, "application_id", APPLICATION_ID)
            .unwrap();
        db.pragma_update(None, "user_version", 99).unwrap();
    }
    let error = expect_code(
        TaskStore::open(new_version.clone()).await,
        TaskErrorCode::FailedPrecondition,
    );
    assert!(error.message.contains("99"));
    let db = Connection::open(new_version).unwrap();
    let version: i64 = db
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .unwrap();
    assert_eq!(version, 99);
    let unrelated = directory.path().join("external.sqlite3");
    Connection::open(&unrelated)
        .unwrap()
        .execute_batch("CREATE TABLE unrelated (n INT);")
        .unwrap();
    expect_code(
        TaskStore::open(unrelated).await,
        TaskErrorCode::FailedPrecondition,
    );
    let error = expect_code(
        TaskStore::open(directory.path().to_owned()).await,
        TaskErrorCode::Internal,
    );
    assert!(error.message.contains("打开任务数据库"));
}

#[tokio::test]
async fn cancellation_between_claim_and_dispatch_cannot_return_to_queue() {
    let (_dir, _, store) = fixture().await;
    let mut worker = target("echo", "pkg", "1.0", u64::MAX, &["work", "old"]);
    worker.cooperative_actions.push("work".into());
    let task = store
        .submit(worker.clone(), "work".into(), "r".into(), Object::new())
        .await
        .unwrap();
    let claim = store.claim(vec![worker.clone()]).await.unwrap().unwrap();
    let id = task.task_id;
    let signal = claim.cancellation.unwrap();
    assert_eq!(claim.snapshot.cancellation_requested, Some(false));
    assert_eq!(
        store
            .get(id.clone(), None)
            .await
            .unwrap()
            .cancellation_requested,
        Some(false)
    );
    expect_code(
        store.cancel(id.clone(), Some("other".into())).await,
        TaskErrorCode::NotFound,
    );
    assert!(!signal.requested());
    let accepted = store.cancel(id.clone(), None).await.unwrap();
    assert_eq!(accepted.state, TaskState::Running);
    assert_eq!(accepted.cancellation_requested, Some(true));
    assert_eq!(store.cancel(id.clone(), None).await.unwrap(), accepted);
    assert!(signal.requested());
    store.release(id.clone()).await.unwrap();
    let done = store.cancel(id, None).await.unwrap();
    assert_eq!(done.state, TaskState::Cancelled);
    assert_eq!(done.generation, None);
    assert_eq!(done.cancellation_requested, None);
    assert_eq!(
        done.output,
        Some(object(json!({"executionGeneration": u64::MAX.to_string()})))
    );
    assert!(store.claim(vec![worker]).await.unwrap().is_none());
    store.close().await.unwrap();
}

#[tokio::test]
async fn confirmed_cancel_late_success_and_crash_have_distinct_outcomes() {
    let (_dir, path, store) = fixture().await;
    let mut worker = target("echo", "pkg", "1.0", 42, &["work", "old"]);
    worker.cooperative_actions.push("work".into());
    for (key, final_state) in [
        ("confirmed", Some(TaskState::Cancelled)),
        ("published", Some(TaskState::Succeeded)),
        ("crash", None),
    ] {
        let task = store
            .submit(worker.clone(), "work".into(), key.into(), Object::new())
            .await
            .unwrap();
        let claim = store.claim(vec![worker.clone()]).await.unwrap().unwrap();
        assert_eq!(claim.snapshot.task_id, task.task_id);
        expect_code(
            store
                .finish(task.task_id.clone(), TaskState::Cancelled, None, None)
                .await,
            TaskErrorCode::FailedPrecondition,
        );
        assert_eq!(
            store
                .cancel(task.task_id.clone(), None)
                .await
                .unwrap()
                .cancellation_requested,
            Some(true)
        );
        if let Some(state) = final_state {
            store
                .finish(task.task_id.clone(), state, None, None)
                .await
                .unwrap();
            let done = store.get(task.task_id, None).await.unwrap();
            assert_eq!(done.state, state);
            assert_eq!(done.cancellation_requested, None);
            assert_eq!(
                done.generation,
                (state == TaskState::Succeeded).then_some(42)
            );
        }
    }
    let old = store
        .submit(worker.clone(), "old".into(), "r".into(), Object::new())
        .await
        .unwrap();
    let claim = store.claim(vec![worker.clone()]).await.unwrap().unwrap();
    assert!(claim.cancellation.is_none());
    expect_code(
        store.cancel(old.task_id, None).await,
        TaskErrorCode::FailedPrecondition,
    );
    store.close().await.unwrap();
    let store = TaskStore::open(path).await.unwrap();
    let crash = store
        .get_by_key("echo".into(), "work".into(), "crash".into())
        .await
        .unwrap();
    assert_eq!(crash.state, TaskState::OutcomeUnknown);
    assert_eq!(crash.generation, Some(42));
    assert_eq!(crash.cancellation_requested, None);
    assert!(store.claim(vec![worker]).await.unwrap().is_none());
    store.close().await.unwrap();
}
