use super::*;
use crate::{ipc, service::RunnerService};
use std::sync::Arc;

async fn attempt(state: &Path, node_id: Uuid) -> Result<Option<Link>> {
    let deadline = Instant::now() + READY_BUDGET;
    let guard = lock(state, deadline).await?;
    recovery::probe(
        state,
        &state.join("terminal-pty"),
        node_id,
        deadline,
        &guard,
    )
    .await
}

fn save(state: &Path, claim: &OwnerRecord) {
    fs::write(
        state.join("terminal-pty/owner.json"),
        serde_json::to_vec(claim).unwrap(),
    )
    .unwrap();
}

#[tokio::test]
async fn missing_pipe_and_exited_process_archive_each_legacy_phase_once() {
    let mut child = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "no_test_selected", "--quiet"])
        .stdout(std::process::Stdio::null())
        .spawn()
        .unwrap();
    assert!(child.wait().unwrap().success());
    for phase in [
        OwnerState::Starting,
        OwnerState::Running,
        OwnerState::Retiring,
    ] {
        let (root, node, mut old) = state_with_claim(phase);
        let state = root.path();
        old.pid = child.id();
        save(state, &old);
        assert!(attempt(state, node).await.unwrap().is_none());
        let diagnostic = owners::lost_diagnostic_path(state, old.owner_id);
        link::verify_loss(&old, &diagnostic).unwrap();
        let bytes = fs::read(&diagnostic).unwrap();
        old.state = OwnerState::Lost;
        assert_eq!(owners::read_owner(state).unwrap(), Some(old.clone()));
        let held = link::lock_previous_runner(state).unwrap();
        assert!(attempt(state, node).await.is_err());
        drop(held);
        fs::write(&diagnostic, b"{}").unwrap();
        assert!(attempt(state, node).await.is_err());
        fs::write(&diagnostic, &bytes).unwrap();
        assert!(attempt(state, node).await.unwrap().is_none());
        assert_eq!(fs::read(&diagnostic).unwrap(), bytes);
        let next = owners::RunnerOwnership::acquire(state, node).unwrap();
        assert_ne!(next.record().owner_id, old.owner_id);
    }
}

#[tokio::test]
async fn missing_pipe_cannot_override_live_pid_bad_claim_pending_or_lock() {
    let (root, node, old) = state_with_claim(OwnerState::Running);
    let state = root.path();
    let directory = state.join("terminal-pty");
    for claim in [
        OwnerRecord {
            pid: std::process::id(),
            ..old.clone()
        },
        OwnerRecord {
            pid: 0,
            ..old.clone()
        },
        OwnerRecord {
            pid: u32::MAX,
            ..old.clone()
        },
        OwnerRecord {
            started_at_unix_ms: 0,
            ..old.clone()
        },
        OwnerRecord {
            started_at_unix_ms: u64::MAX,
            ..old.clone()
        },
        OwnerRecord {
            node_id: Uuid::new_v4(),
            ..old.clone()
        },
        OwnerRecord {
            protocol: 0,
            ..old.clone()
        },
        OwnerRecord {
            owner_id: Uuid::nil(),
            ..old.clone()
        },
    ] {
        save(state, &claim);
        assert!(attempt(state, node).await.is_err());
        assert_eq!(owners::read_owner(state).unwrap(), Some(claim));
    }
    save(state, &old);
    files::publish_dev_intent(&directory, node).unwrap();
    assert!(attempt(state, node).await.is_err());
    assert!(start(state).await.is_err());
    assert!(files::activation_pending(&directory).unwrap());
    files::clear_dev_intent(&directory).unwrap();
    let held = link::lock_previous_runner(state).unwrap();
    assert!(attempt(state, node).await.is_err());
    drop(held);
    fs::remove_file(directory.join("runner.lock")).unwrap();
    assert!(attempt(state, node).await.is_err());
    assert_eq!(owners::read_owner(state).unwrap(), Some(old));
    assert!(!state.join("terminal-pty-owner-history").exists());
}

#[tokio::test]
async fn activation_contention_cannot_archive_an_owner_replaced_while_waiting() {
    let (root, node, mut old) = state_with_claim(OwnerState::Running);
    let state = root.path();
    let guard = lock(state, Instant::now()).await.unwrap();
    let competing = attempt(state, node);
    tokio::pin!(competing);
    tokio::select! {
        biased;
        _ = &mut competing => panic!("不应绕过另一调用持有的激活锁"),
        _ = tokio::task::yield_now() => (),
    }
    old.owner_id = Uuid::new_v4();
    old.pid = std::process::id();
    save(state, &old);
    drop(guard);
    assert!(competing.await.is_err());
    assert_eq!(owners::read_owner(state).unwrap(), Some(old));
    assert!(!state.join("terminal-pty-owner-history").exists());
}

#[tokio::test]
async fn live_runner_reconnects_but_wrong_owner_never_looks_absent() {
    let (root, node, old) = state_with_claim(OwnerState::Running);
    let state = root.path();
    let listener = ipc::Listener::bind(state, node).unwrap();
    let serving = tokio::spawn(listener.run(Arc::new(RunnerService::new(node, old.owner_id))));
    let held = link::lock_previous_runner(state).unwrap();
    assert_eq!(start(state).await.unwrap().owner_id(), old.owner_id);
    drop(held);
    let foreign = OwnerRecord {
        owner_id: Uuid::new_v4(),
        ..old
    };
    save(state, &foreign);
    assert!(attempt(state, node).await.is_err());
    assert_eq!(owners::read_owner(state).unwrap(), Some(foreign));
    assert!(!state.join("terminal-pty-owner-history").exists());
    serving.abort();
    assert!(serving.await.unwrap_err().is_cancelled());
}
