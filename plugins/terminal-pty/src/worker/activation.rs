mod files;
mod platform;

use super::link::{self, Link};
use crate::{
    activation::{ActivationMarker, read_node_identity},
    model::{PROTOCOL_VERSION, Request, Response, RunState},
    owner::{self as owners, OwnerRecord, OwnerState},
};
use anyhow::{Context, Result, bail, ensure};
use std::{fs, path::Path, time::Duration};
use tokio::time::{Instant, sleep};
use uuid::Uuid;

const READY_BUDGET: Duration = Duration::from_secs(4);
const RETIRE_BUDGET: Duration = Duration::from_secs(4);
const PROBE_INTERVAL: Duration = Duration::from_millis(100);

pub(super) async fn start(state: &Path) -> Result<Link> {
    let deadline = Instant::now() + READY_BUDGET;
    let guard = lock(state, deadline).await?;
    let identity = read_node_identity(state).context("读取节点身份失败")?;
    files::mark_managed(state)?;
    let directory = state.join("terminal-pty");
    files::private_directory(&directory)?;
    let pending = files::activation_pending(&directory)?;
    let existing = if pending {
        link::probe_starting(state, identity.node_id, deadline).await?
    } else {
        // 无启动意图时必须用严格探测；有旧 claim 但端点不可达不能当作无 Runner。
        link::probe(state, identity.node_id).await?
    };
    if let Some(link) = existing {
        files::clear_dev_intent(&directory)?;
        return Ok(link);
    }
    let systemd = platform::use_systemd()?;
    if pending && systemd && crate::owner::read_owner(state)?.is_none() {
        files::finish_untriggered_systemd_marker(&directory, identity.node_id)?;
    }
    if !pending {
        let source = std::env::current_exe().context("无法定位已经宿主校验的插件程序")?;
        let copy_directory = directory.clone();
        let (binary, digest) =
            tokio::task::spawn_blocking(move || files::version_copy(&source, &copy_directory))
                .await
                .context("发布 Runner 分版本副本的任务意外退出")??;
        if systemd {
            files::publish_activation(
                &directory,
                &binary,
                &ActivationMarker {
                    protocol: PROTOCOL_VERSION,
                    node_id: identity.node_id,
                    binary_sha256: digest,
                    request_id: Uuid::new_v4(),
                },
            )?;
        } else {
            // 启动请求结果未知时不贸然再次派发；由 Runner 建立所有者身份后清除此意图。
            files::publish_dev_intent(&directory, identity.node_id)?;
            if let Err(error) = platform::spawn(&binary, state, identity.node_id) {
                files::clear_dev_intent(&directory)?;
                return Err(error);
            }
        }
    }
    // Runner 获取同一把锁建立持久身份，等待握手前必须释放发布锁。
    drop(guard);
    loop {
        if let Some(link) = link::probe_starting(state, identity.node_id, deadline).await? {
            let _guard = lock(state, deadline).await?;
            let current = link::probe(state, identity.node_id)
                .await?
                .context("待确认的 Runner 已不可达")?;
            ensure!(
                current.owner_id() == link.owner_id(),
                "待确认的 Runner 身份已变化"
            );
            files::clear_dev_intent(&directory)?;
            return Ok(current);
        }
        ensure!(
            Instant::now() < deadline,
            "等待 PTY Runner 确认身份超时；已发布的启动请求不会被覆盖或再次派发"
        );
        sleep(PROBE_INTERVAL).await;
    }
}

pub(super) async fn owner(mode: &str, state: &Path) -> Result<()> {
    ensure!(
        matches!(mode, "check" | "retire"),
        "未知的终端所有者维护命令"
    );
    let deadline = Instant::now() + RETIRE_BUDGET;
    let _lock = lock(state, deadline).await?;
    let identity = read_node_identity(state).context("读取节点身份失败")?;
    let directory = state.join("terminal-pty");
    if !files::existing_directory(&directory)? {
        ensure!(
            link::probe(state, identity.node_id).await?.is_none(),
            "没有私有目录但出现 Runner，不能确认所有者状态"
        );
        return Ok(());
    }
    let claim = owners::read_owner(state)?;
    if let Some(claim) = &claim
        && claim.state == OwnerState::Stopped
    {
        ensure!(
            claim.protocol == PROTOCOL_VERSION
                && claim.node_id == identity.node_id
                && !claim.owner_id.is_nil(),
            "退役证明的节点、协议或所有者身份错误"
        );
        link::wait_retired(state, identity.node_id, claim.owner_id, deadline).await?;
        if mode == "retire" {
            remove_retired(&directory, deadline).await?;
        }
        return Ok(());
    }
    if let Some(claim) = &claim
        && claim.state == OwnerState::Lost
    {
        validate_claim(claim, identity.node_id)?;
        ensure!(
            !files::activation_pending(&directory)?,
            "有未确认的启动意图，不能清理旧 Runner 遗失状态"
        );
        let runner = link::lock_previous_runner(state)?;
        let current = owners::read_owner(state)?.context("旧 Runner 遗失状态记录消失")?;
        validate_claim(&current, identity.node_id)?;
        ensure!(same_claim(claim, &current), "旧 Runner 遗失记录已变化");
        link::verify_loss(
            &current,
            &owners::lost_diagnostic_path(state, current.owner_id),
        )?;
        ensure!(
            link::endpoint_absent(state, identity.node_id, deadline).await?,
            "本机 Runner 端点仍接受连接，不能清理遗失状态"
        );
        drop(runner);
        if mode == "retire" {
            remove_retired(&directory, deadline).await?;
        }
        return Ok(());
    }
    if let Some(claim) = &claim
        && claim.state == OwnerState::Starting
    {
        validate_claim(claim, identity.node_id)?;
        ensure!(
            !files::activation_pending(&directory)?,
            "有未确认的 Runner 启动请求，不能核实启动状态"
        );
        if link::endpoint_absent(state, identity.node_id, deadline).await? {
            let runner = link::lock_previous_runner(state)?;
            let current = owners::read_owner(state)?.context("启动中的 Runner 身份记录消失")?;
            validate_claim(&current, identity.node_id)?;
            ensure!(same_claim(claim, &current), "启动中的 Runner 身份发生变化");
            ensure!(
                current.state == OwnerState::Starting,
                "Runner 已离开 Starting 状态，不能按启动残留退役"
            );
            ensure!(
                link::endpoint_absent(state, identity.node_id, deadline).await?,
                "Runner 端点在核对期间重新出现"
            );
            if mode == "retire" {
                return recover_stale_owner(
                    state,
                    &directory,
                    identity.node_id,
                    &current,
                    deadline,
                    runner,
                )
                .await;
            }
            drop(runner);
            return Ok(());
        }
    }
    if let Some(claim) = &claim
        && matches!(claim.state, OwnerState::Running | OwnerState::Retiring)
    {
        validate_claim(claim, identity.node_id)?;
        ensure!(
            !files::activation_pending(&directory)?,
            "有未确认的 Runner 启动请求，不能核实退役状态"
        );
        if link::endpoint_absent(state, identity.node_id, deadline).await? {
            let runner = link::lock_previous_runner(state)?;
            let current = owners::read_owner(state)?.context("旧 Runner 的身份记录消失")?;
            validate_claim(&current, identity.node_id)?;
            ensure!(
                same_claim(claim, &current),
                "退役核对期间 Runner 身份发生变化"
            );
            ensure!(
                link::endpoint_absent(state, identity.node_id, deadline).await?,
                "Runner 端点在核对期间重新出现"
            );
            if mode == "retire" {
                return recover_stale_owner(
                    state,
                    &directory,
                    identity.node_id,
                    &current,
                    deadline,
                    runner,
                )
                .await;
            }
            drop(runner);
            return Ok(());
        }
    }
    let Some(link) = link::probe(state, identity.node_id).await? else {
        ensure!(
            !files::activation_pending(&directory)?,
            "PTY Runner 有未确认的启动请求，不能清理所有者状态"
        );
        if mode == "retire" {
            fs::remove_dir_all(&directory).context("清理尚未启动所有者的 PTY 私有目录失败")?;
        }
        return Ok(());
    };
    let Response::Listed { runs, .. } = link
        .request(Request::List {
            request_id: Uuid::new_v4(),
        })
        .await?
    else {
        bail!("Runner 没有返回会话列表，无法确认可退役");
    };
    let active: Vec<_> = runs
        .iter()
        .filter(|run| matches!(run.state, RunState::Running | RunState::Stopping))
        .map(|run| format!("{}/{}", run.run.instance_id, run.run.run_id))
        .collect();
    ensure!(
        active.is_empty(),
        "PTY Runner 仍持有活动会话，不能卸载：{}",
        active.join(", ")
    );
    if mode == "check" {
        return Ok(());
    }
    link.retire().await?;
    link::wait_retired(state, identity.node_id, link.owner_id(), deadline).await?;
    remove_retired(&directory, deadline).await
}

fn validate_claim(claim: &OwnerRecord, node_id: Uuid) -> Result<()> {
    ensure!(
        claim.protocol == PROTOCOL_VERSION && claim.node_id == node_id && !claim.owner_id.is_nil(),
        "旧 Runner 记录的节点、协议或所有者身份不匹配，不能异常退役"
    );
    Ok(())
}

fn same_claim(previous: &OwnerRecord, current: &OwnerRecord) -> bool {
    current.owner_id == previous.owner_id
        && current.state == previous.state
        && current.protocol == previous.protocol
        && current.node_id == previous.node_id
        && current.pid == previous.pid
        && current.started_at_unix_ms == previous.started_at_unix_ms
}

async fn recover_stale_owner(
    state: &Path,
    directory: &Path,
    node_id: Uuid,
    original: &OwnerRecord,
    deadline: Instant,
    runner: owners::RunnerLock,
) -> Result<()> {
    ensure!(
        !files::activation_pending(directory)?,
        "PTY Runner 有未确认的启动请求，不能异常退役"
    );
    let current = owners::read_owner(state)?.context("旧 Runner 的持久身份记录已不存在")?;
    validate_claim(&current, node_id)?;
    ensure!(
        same_claim(original, &current)
            && matches!(
                current.state,
                OwnerState::Starting | OwnerState::Running | OwnerState::Retiring
            ),
        "旧 Runner 身份或状态已改变，不能异常退役"
    );
    ensure!(
        !files::activation_pending(directory)?,
        "检查期间出现激活请求，不能异常退役"
    );
    ensure!(
        link::endpoint_absent(state, node_id, deadline).await?,
        "本机 Runner 端点仍接受连接，不能异常退役"
    );
    let reason = "显式退役时旧 Runner 生命周期锁已释放，且本机端点不可连接；旧 PTY 运行不恢复";
    // 移交已经独占的旧生命周期锁，在本目录外落盘遗失诊断。
    let proof = tokio::time::timeout_at(
        deadline,
        owners::recover_stale(state, node_id, original.owner_id, reason, runner),
    )
    .await
    .context("核对并记录旧 Runner 遗失超时，未清理状态")??;
    ensure!(
        proof.owner_id == original.owner_id,
        "旧 Runner 遗失证明不匹配原所有者"
    );
    link::verify_loss(&current, &proof.diagnostic)?;
    // 持有外层激活锁，关闭 Windows 文件句柄后才可以删除原生命周期锁。
    drop(proof);
    remove_retired(directory, deadline).await
}

async fn remove_retired(directory: &Path, deadline: Instant) -> Result<()> {
    loop {
        match files::remove_retired(directory) {
            Ok(()) => return Ok(()),
            Err(error) if cfg!(windows) && Instant::now() < deadline => {
                // Windows 释放独占锁早于进程退出；映像仍被加载时，等待片刻再清理。
                let _ = error;
                sleep(PROBE_INTERVAL).await;
            }
            Err(error) => return Err(error).context("清理已退役的 PTY Runner 私有目录失败"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state_with_claim(phase: OwnerState) -> (tempfile::TempDir, Uuid, OwnerRecord) {
        let root = tempfile::tempdir().unwrap();
        let node_id = Uuid::new_v4();
        fs::write(
            root.path().join("node-identity.json"),
            serde_json::to_vec(&serde_json::json!({"nodeId":node_id})).unwrap(),
        )
        .unwrap();
        let directory = root.path().join("terminal-pty");
        files::private_directory(&directory).unwrap();
        let claim = OwnerRecord {
            protocol: PROTOCOL_VERSION,
            node_id,
            owner_id: Uuid::new_v4(),
            state: phase,
            pid: 1,
            started_at_unix_ms: 1,
        };
        fs::write(
            directory.join("owner.json"),
            serde_json::to_vec(&claim).unwrap(),
        )
        .unwrap();
        fs::write(directory.join("runner.lock"), b"").unwrap();
        (root, node_id, claim)
    }

    #[tokio::test]
    async fn only_explicit_retire_can_recover_a_stale_running_owner() {
        let (root, node_id, old) = state_with_claim(OwnerState::Running);
        owner("check", root.path()).await.unwrap();
        assert_eq!(
            owners::read_owner(root.path()).unwrap().unwrap().owner_id,
            old.owner_id,
            "read-only removal preflight must preserve the stale claim"
        );
        owner("retire", root.path()).await.unwrap();
        assert!(owners::read_owner(root.path()).unwrap().is_none());
        assert!(link::probe(root.path(), node_id).await.unwrap().is_none());
        link::verify_loss(
            &old,
            &owners::lost_diagnostic_path(root.path(), old.owner_id),
        )
        .unwrap();
    }

    #[tokio::test]
    async fn activation_or_held_runner_lock_blocks_recovery() {
        let (root, _, _) = state_with_claim(OwnerState::Running);
        let directory = root.path().join("terminal-pty");
        files::publish_dev_intent(&directory, Uuid::new_v4()).unwrap();
        assert!(owner("retire", root.path()).await.is_err());
        files::clear_dev_intent(&directory).unwrap();
        let held = link::lock_previous_runner(root.path()).unwrap();
        assert!(owner("retire", root.path()).await.is_err());
        assert!(directory.join("owner.json").is_file());
        drop(held);
        let (root, node_id, starting) = state_with_claim(OwnerState::Starting);
        owner("check", root.path()).await.unwrap();
        assert_eq!(
            owners::read_owner(root.path()).unwrap().unwrap().owner_id,
            starting.owner_id,
            "read-only preflight must preserve a stale Starting claim"
        );
        owner("retire", root.path()).await.unwrap();
        assert!(owners::read_owner(root.path()).unwrap().is_none());
        link::verify_loss(
            &starting,
            &owners::lost_diagnostic_path(root.path(), starting.owner_id),
        )
        .unwrap();
        assert!(link::probe(root.path(), node_id).await.unwrap().is_none());

        let (root, _, _) = state_with_claim(OwnerState::Starting);
        files::publish_dev_intent(&root.path().join("terminal-pty"), Uuid::new_v4()).unwrap();
        assert!(owner("retire", root.path()).await.is_err());
        assert!(owners::read_owner(root.path()).unwrap().is_some());
    }
}

async fn lock(state: &Path, deadline: Instant) -> Result<fs::File> {
    let file = files::activation_lock(state)?;
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(file),
            Err(std::fs::TryLockError::WouldBlock) if Instant::now() < deadline => {
                sleep(PROBE_INTERVAL).await
            }
            Err(std::fs::TryLockError::WouldBlock) => {
                bail!("另一个 Worker 正在激活或退役 PTY Runner")
            }
            Err(error) => return Err(error).context("无法锁定 PTY Runner 激活状态"),
        }
    }
}
