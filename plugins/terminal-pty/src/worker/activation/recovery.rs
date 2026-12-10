use super::{Link, files, link, validate_claim};
use crate::{
    boot::BootIdentity,
    owner::{self as owners, OwnerRecord, OwnerState},
};
use anyhow::{Context, Result, ensure};
use std::{
    fs,
    io::ErrorKind,
    os::unix::fs::{FileTypeExt, MetadataExt},
    path::Path,
};
use tokio::time::Instant;
use uuid::Uuid;

pub(super) async fn probe(
    state: &Path,
    directory: &Path,
    node_id: Uuid,
    deadline: Instant,
    activation: &fs::File,
) -> Result<Option<Link>> {
    let existing = tokio::time::timeout_at(deadline, link::probe(state, node_id))
        .await
        .context("核对 PTY Runner 所有者超时")?;
    if let Ok(Some(_)) = &existing {
        return existing;
    }
    let claim = owners::read_owner(state)?;
    if let Some(claim) = claim
        && claim.boot.is_some()
        && let Ok(boot) = BootIdentity::current()
        && recover(
            state, directory, node_id, claim, &boot, deadline, activation,
        )
        .await?
    {
        return Ok(None);
    }
    existing
}

async fn recover(
    state: &Path,
    directory: &Path,
    node_id: Uuid,
    mut previous: OwnerRecord,
    boot: &BootIdentity,
    deadline: Instant,
    _activation: &fs::File,
) -> Result<bool> {
    if previous.state == OwnerState::Stopped
        || !previous
            .boot
            .as_ref()
            .is_some_and(|prior| prior.is_previous_boot(boot))
    {
        return Ok(false);
    }
    validate_claim(&previous, node_id)?;
    ensure!(
        !files::activation_pending(directory)?,
        "有未确认的启动意图，不能恢复上一启动周期的 PTY Runner"
    );
    let runner = link::lock_previous_runner(state)?;
    ensure!(
        owners::read_owner(state)?.as_ref() == Some(&previous),
        "恢复核对期间旧 PTY Runner 身份发生变化"
    );
    let endpoint = directory.join("runner.sock");
    let socket = socket_identity(&endpoint)?;
    ensure!(
        link::endpoint_absent(state, node_id, deadline).await?,
        "本机 PTY Runner 端点仍接受连接，不能恢复旧所有者"
    );
    let (_runner, _proof) = if previous.state == OwnerState::Lost {
        (Some(runner), None)
    } else {
        let reason = "同一 Linux 节点进入新的启动周期，旧 Runner 生命周期锁和本机端点均已核对；旧 PTY 会话不恢复";
        let proof = tokio::time::timeout_at(
            deadline,
            owners::recover_stale(state, &previous, reason, runner),
        )
        .await
        .context("归档上一启动周期的 PTY Runner 遗失超时")??;
        (None, Some(proof))
    };
    previous.state = OwnerState::Lost;
    link::verify_loss(
        &previous,
        &owners::lost_diagnostic_path(state, previous.owner_id),
    )?;
    ensure!(
        owners::read_owner(state)?.as_ref() == Some(&previous)
            && !files::activation_pending(directory)?,
        "归档后 PTY Runner 的身份或启动意图已变化，不能清理旧端点"
    );
    ensure!(
        link::endpoint_absent(state, node_id, deadline).await?
            && socket_identity(&endpoint)? == socket,
        "PTY Runner 端点在核对期间变化，不能清理旧端点"
    );
    if socket.is_some() {
        // 激活锁和生命周期锁都仍持有；只清理核对过的旧 socket inode。
        fs::remove_file(&endpoint).context("清理上一启动周期的 PTY Runner socket 失败")?;
        fs::File::open(directory)?
            .sync_all()
            .context("同步 PTY Runner 端点清理失败")?;
    }
    Ok(true)
}

fn socket_identity(path: &Path) -> Result<Option<(u64, u64)>> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => {
            ensure!(
                metadata.file_type().is_socket() && metadata.uid() == unsafe { libc::geteuid() },
                "PTY Runner 端点不是当前用户的 Unix socket，拒绝自动清理"
            );
            Ok(Some((metadata.dev(), metadata.ino())))
        }
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).context("无法核对旧 PTY Runner socket 文件"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::PROTOCOL_VERSION;
    use std::{os::unix::net::UnixListener, time::Duration};

    fn fixture() -> (tempfile::TempDir, OwnerRecord, BootIdentity) {
        let state = tempfile::tempdir().unwrap();
        let directory = state.path().join("terminal-pty");
        files::private_directory(&directory).unwrap();
        fs::write(directory.join("runner.lock"), b"").unwrap();
        let current = BootIdentity {
            boot_id: Uuid::new_v4().to_string(),
            machine_id: Uuid::new_v4().simple().to_string(),
        };
        let claim = OwnerRecord {
            protocol: PROTOCOL_VERSION,
            node_id: Uuid::new_v4(),
            owner_id: Uuid::new_v4(),
            state: OwnerState::Running,
            pid: 1,
            started_at_unix_ms: 1,
            boot: Some(BootIdentity {
                boot_id: Uuid::new_v4().to_string(),
                machine_id: current.machine_id.clone(),
            }),
        };
        save(state.path(), &claim);
        (state, claim, current)
    }

    fn save(state: &Path, claim: &OwnerRecord) {
        fs::write(
            state.join("terminal-pty/owner.json"),
            serde_json::to_vec(claim).unwrap(),
        )
        .unwrap();
    }

    async fn attempt(state: &Path, claim: &OwnerRecord, boot: &BootIdentity) -> Result<bool> {
        let deadline = Instant::now() + Duration::from_secs(2);
        let guard = super::super::lock(state, deadline).await?;
        recover(
            state,
            &state.join("terminal-pty"),
            claim.node_id,
            claim.clone(),
            boot,
            deadline,
            &guard,
        )
        .await
    }

    #[tokio::test]
    async fn preserves_legacy_same_boot_foreign_and_invalid_claims() {
        let (state, mut claim, boot) = fixture();
        let endpoint = state.path().join("terminal-pty/runner.sock");
        drop(UnixListener::bind(&endpoint).unwrap());
        let foreign = BootIdentity {
            machine_id: Uuid::new_v4().simple().to_string(),
            ..claim.boot.clone().unwrap()
        };
        let invalid = BootIdentity {
            boot_id: "not-a-canonical-uuid".into(),
            ..boot.clone()
        };
        for prior in [None, Some(boot.clone()), Some(foreign), Some(invalid)] {
            claim.boot = prior;
            save(state.path(), &claim);
            assert!(!attempt(state.path(), &claim, &boot).await.unwrap());
            assert!(endpoint.exists());
            assert_eq!(
                owners::read_owner(state.path()).unwrap(),
                Some(claim.clone())
            );
            assert!(link::probe(state.path(), claim.node_id).await.is_err());
        }
    }

    #[tokio::test]
    async fn prior_boot_archives_before_clearing_the_stale_socket_and_allows_bind() {
        let (state, claim, boot) = fixture();
        let endpoint = state.path().join("terminal-pty/runner.sock");
        let adjacent = state.path().join("terminal-pty/keep");
        fs::write(&adjacent, b"unrelated").unwrap();
        drop(UnixListener::bind(&endpoint).unwrap());
        assert!(attempt(state.path(), &claim, &boot).await.unwrap());
        assert!(
            link::probe(state.path(), claim.node_id)
                .await
                .unwrap()
                .is_none()
        );
        link::verify_loss(
            &claim,
            &owners::lost_diagnostic_path(state.path(), claim.owner_id),
        )
        .unwrap();
        assert_eq!(fs::read(adjacent).unwrap(), b"unrelated");
        let next = owners::RunnerOwnership::acquire(state.path(), claim.node_id).unwrap();
        assert_ne!(next.record().owner_id, claim.owner_id);
        let _endpoint = crate::ipc::Listener::bind(state.path(), claim.node_id).unwrap();
    }

    #[tokio::test]
    async fn resumes_only_a_verified_lost_claim_after_interruption() {
        let (state, claim, boot) = fixture();
        let directory = state.path().join("terminal-pty");
        let deadline = Instant::now() + Duration::from_secs(2);
        let activation = super::super::lock(state.path(), deadline).await.unwrap();
        let endpoint = directory.join("runner.sock");
        drop(UnixListener::bind(&endpoint).unwrap());
        let runner = link::lock_previous_runner(state.path()).unwrap();
        let proof = owners::recover_stale(state.path(), &claim, "已归档，尚未清理端点", runner)
            .await
            .unwrap();
        let diagnostic = proof.diagnostic.clone();
        drop(proof);
        drop(activation);
        let lost = owners::read_owner(state.path()).unwrap().unwrap();
        assert_eq!(lost.state, OwnerState::Lost);
        assert!(endpoint.exists());
        let bytes = fs::read(&diagnostic).unwrap();
        fs::write(&diagnostic, b"{}").unwrap();
        assert!(attempt(state.path(), &lost, &boot).await.is_err());
        assert!(endpoint.exists());
        fs::write(&diagnostic, bytes).unwrap();
        assert!(attempt(state.path(), &lost, &boot).await.unwrap());
        assert!(!endpoint.exists());
    }

    #[tokio::test]
    async fn rejects_competing_locks_activation_listener_and_non_socket() {
        let (state, claim, boot) = fixture();
        let directory = state.path().join("terminal-pty");
        let endpoint = directory.join("runner.sock");
        let competing_activation = super::super::lock(state.path(), Instant::now())
            .await
            .unwrap();
        assert!(
            super::super::lock(state.path(), Instant::now())
                .await
                .is_err()
        );
        drop(competing_activation);
        let competing_runner = link::lock_previous_runner(state.path()).unwrap();
        assert!(attempt(state.path(), &claim, &boot).await.is_err());
        drop(competing_runner);
        files::publish_dev_intent(&directory, claim.node_id).unwrap();
        assert!(attempt(state.path(), &claim, &boot).await.is_err());
        files::clear_dev_intent(&directory).unwrap();
        let listener = UnixListener::bind(&endpoint).unwrap();
        assert!(attempt(state.path(), &claim, &boot).await.is_err());
        assert!(endpoint.exists());
        drop(listener);
        fs::remove_file(&endpoint).unwrap();
        let target = directory.join("other-file");
        fs::write(&target, b"not a socket").unwrap();
        std::os::unix::fs::symlink(&target, &endpoint).unwrap();
        assert!(attempt(state.path(), &claim, &boot).await.is_err());
        assert!(fs::symlink_metadata(&endpoint).unwrap().is_symlink());
        assert_eq!(
            owners::read_owner(state.path()).unwrap(),
            Some(claim.clone())
        );
        assert!(!owners::lost_diagnostic_path(state.path(), claim.owner_id).exists());
    }
}
