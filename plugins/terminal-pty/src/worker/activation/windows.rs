use super::{Link, files, link, owners, read_node_identity, validate_claim};
use crate::owner::{OwnerRecord, OwnerState};
use anyhow::{Context, Result, bail, ensure};
use std::{
    fs, io,
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    path::Path,
    time::{SystemTime, UNIX_EPOCH},
};
use tokio::time::Instant;
use uuid::Uuid;
use windows_sys::Win32::{
    Foundation::{ERROR_INVALID_PARAMETER, WAIT_FAILED, WAIT_OBJECT_0, WAIT_TIMEOUT},
    System::Threading::{OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject},
};

pub(super) async fn probe(
    state: &Path,
    directory: &Path,
    node_id: Uuid,
    deadline: Instant,
    _activation: &fs::File,
) -> Result<Option<Link>> {
    let Some(mut previous) = owners::read_owner(state)? else {
        return link::probe(state, node_id).await;
    };
    validate_claim(&previous, node_id)?;
    if previous.state == OwnerState::Stopped {
        return link::probe(state, node_id).await;
    }
    // 活 Runner 持锁，直接按原协议握手；锁不可核实也只能接回，不能新启。
    let runner = match link::lock_previous_runner(state) {
        Ok(lock) if link::endpoint_absent(state, node_id, deadline).await? => lock,
        other => {
            let current = link::probe(state, node_id).await;
            let link = match other {
                Err(error) => current.context(error)?,
                Ok(_) => current?,
            }
            .context("核对期间 PTY Runner 端点或身份已变化，请重试")?;
            ensure!(
                link.owner_id() == previous.owner_id,
                "接回时 PTY Runner 身份已变化，请重试"
            );
            return Ok(Some(link));
        }
    };

    ensure!(
        !files::activation_pending(directory)?
            && owners::read_owner(state)?.as_ref() == Some(&previous)
            && read_node_identity(state)?.node_id == node_id,
        "核对期间 PTY Runner 身份或启动意图已变化，未恢复，请重试"
    );
    // 已经归档但未启动下一代时只核对原证明；两条路径都持锁直到核对完成。
    let proof;
    if previous.state != OwnerState::Lost {
        confirm_exit(&previous)?;
        let reason =
            "Windows 旧 Runner 进程已退出或不存在，生命周期锁已释放且管道缺席；旧 PTY 会话不恢复";
        proof = tokio::time::timeout_at(
            deadline,
            owners::recover_stale(state, &previous, reason, runner),
        )
        .await
        .context("归档旧 PTY Runner 遗失超时，请核对后重试")??;
        ensure!(
            proof.owner_id == previous.owner_id,
            "旧 PTY Runner 遗失证明不匹配，不能启动替代进程"
        );
        previous.state = OwnerState::Lost;
    }
    link::verify_loss(
        &previous,
        &owners::lost_diagnostic_path(state, previous.owner_id),
    )?;
    ensure!(
        owners::read_owner(state)?.as_ref() == Some(&previous)
            && !files::activation_pending(directory)?
            && read_node_identity(state)?.node_id == node_id
            && link::endpoint_absent(state, node_id, deadline).await?,
        "归档后 PTY Runner 身份、启动意图或端点已变化，未启动替代进程，请核对后重试"
    );
    Ok(None)
}

fn confirm_exit(previous: &OwnerRecord) -> Result<()> {
    ensure!(
        !previous.node_id.is_nil()
            && !matches!(previous.pid, 0 | u32::MAX)
            && previous.started_at_unix_ms != 0
            && u128::from(previous.started_at_unix_ms)
                <= SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis(),
        "旧 PTY Runner 的节点、进程号或启动时间无效，不能自动恢复"
    );
    // 异常析构可能先于进程退出解锁；旧记录没有进程创建时间，PID 被复用也保守拒绝。
    let raw = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, previous.pid) };
    if raw.is_null() {
        let error = io::Error::last_os_error();
        if error.raw_os_error() == Some(ERROR_INVALID_PARAMETER as i32) {
            return Ok(());
        }
        return Err(error).context("无法核实旧 PTY Runner 进程是否存在，请核对权限后重试");
    }
    let process = unsafe { OwnedHandle::from_raw_handle(raw) };
    match unsafe { WaitForSingleObject(process.as_raw_handle(), 0) } {
        WAIT_OBJECT_0 => Ok(()),
        WAIT_TIMEOUT => bail!("旧 PTY Runner 进程号仍在使用，无法确认退出，请稍后重试"),
        WAIT_FAILED => {
            Err(io::Error::last_os_error()).context("核实旧 PTY Runner 退出失败，请稍后重试")
        }
        status => bail!("核实旧 PTY Runner 退出返回未知状态 {status}，请核对后重试"),
    }
}
