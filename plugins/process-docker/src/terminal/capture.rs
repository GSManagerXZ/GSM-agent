use super::{Journal, POLL, Run, Service, StreamError, TerminalTarget, disk, journal, unavailable};
use std::{future::pending, time::Duration};
use tokio::{
    io::AsyncReadExt,
    time::{Instant, sleep, sleep_until},
};

const RETRY: Duration = Duration::from_millis(450);
pub(super) const PROBE: Duration = Duration::from_secs(1);
pub(super) const TAIL: Duration = Duration::from_secs(3);

pub(super) async fn serve(
    service: &Service,
    run: Run,
    target: &TerminalTarget,
    journal: &Journal,
) -> Result<(), StreamError> {
    // 每个订阅可竞争成为唯一采集者。采集不等待任何 gRPC 输出额度；最后一个订阅退出后
    // 释放本地连接和锁，绝不 shutdown 容器 stdin。下一任用持久 gap 标记未监视区间。
    let mut writer = loop {
        // 启动预接或其他订阅正在采集时，只读持久窗口，不反复争用全局生命周期锁。
        let check = journal.clone();
        if disk(move || check.writing()).await? {
            sleep(POLL).await;
            continue;
        }
        let guard = match service.journal_guard(run.instance, run.id) {
            Ok(guard) => guard,
            Err(error) if error.is_unavailable() => {
                sleep(POLL).await;
                continue;
            }
            Err(error) => return Err(error.into_stream()),
        };
        let journal = journal.clone();
        if let Some(writer) = disk(move || {
            let _guard = guard;
            journal.claim()
        })
        .await?
        {
            break writer;
        }
        sleep(POLL).await;
    };
    if writer.sealed() {
        return pending().await;
    }
    writer = append(writer, Vec::new()).await?;
    let (mut writer, code) = capture(service, run, target, journal, writer).await?;
    disk(move || writer.finish(code)).await?;
    // 出口由回放支路在已消费全部可读尾部后发出。
    pending().await
}

async fn capture(
    service: &Service,
    run: Run,
    target: &TerminalTarget,
    journal: &Journal,
    mut writer: journal::Writer,
) -> Result<(journal::Writer, Option<i32>), StreamError> {
    let mut buffer = vec![0; journal::CHUNK];
    loop {
        match probe(service, run, target).await? {
            State::Exited(code) | State::Replaced(code) => return Ok((writer, code)),
            State::Waiting | State::Unverified => {
                sleep(RETRY).await;
                continue;
            }
            State::Active => {}
        }
        let mut socket = match target.engine.attach(&target.container_id, false).await {
            Ok(socket) => socket,
            Err(error) if error.is_not_found() || error.is_uncertain() => {
                sleep(RETRY).await;
                continue;
            }
            Err(error) => return Err(unavailable(format!("附着原 Docker 容器失败：{error}"))),
        };
        let mut tail = match probe(service, run, target).await? {
            State::Active => None,
            State::Exited(code) => Some((code, Instant::now() + TAIL)),
            // 未通过 attach 后身份核对，不读这个 socket。
            State::Replaced(code) => return Ok((writer, code)),
            State::Waiting | State::Unverified => {
                drop(socket);
                sleep(RETRY).await;
                continue;
            }
        };
        // 只有 attach 握手和身份复核之后才公布采集已就绪；进程结束会自动释放。
        let mut live = if tail.is_none() {
            let journal = journal.clone();
            Some(disk(move || journal.publish_live()).await?)
        } else {
            None
        };
        let mut check = Instant::now() + PROBE;
        loop {
            let deadline = tail.map_or(check, |(_, deadline)| deadline);
            tokio::select! {
                biased;
                _ = sleep_until(deadline) => {
                    if let Some((code, _)) = tail {
                        // 确认运行已经结束，但本地 Docker 流没有按时送来 EOF；
                        // 此时只能标记遗漏，不能宣称所有尾部都已取回。
                        writer = append(writer, Vec::new()).await?;
                        return Ok((writer, code));
                    }
                    match probe(service, run, target).await? {
                        State::Exited(code) => {
                            drop(live.take());
                            tail = Some((code, Instant::now() + TAIL));
                        }
                        State::Replaced(code) => {
                            writer = append(writer, Vec::new()).await?;
                            return Ok((writer, code));
                        }
                        State::Unverified => break,
                        State::Active | State::Waiting => {}
                    }
                    check = Instant::now() + PROBE;
                }
                read = socket.read(&mut buffer) => match read {
                    Ok(0) => {
                        if let Some((code, _)) = tail {
                            return Ok((writer, code));
                        }
                        if let State::Exited(code) = probe(service, run, target).await? {
                            return Ok((writer, code));
                        }
                        break;
                    }
                    Ok(count) => writer = append(writer, buffer[..count].to_vec()).await?,
                    Err(_) => {
                        if let Some((code, _)) = tail {
                            writer = append(writer, Vec::new()).await?;
                            return Ok((writer, code));
                        }
                        break;
                    }
                }
            }
        }
        // EOF 或读错误只代表传输结束。随后即使 inspect 已结束也必须标记这段未监视区间。
        drop(live);
        drop(socket);
        writer = append(writer, Vec::new()).await?;
        sleep(RETRY).await;
    }
}

pub(super) async fn append(
    mut writer: journal::Writer,
    bytes: Vec<u8>,
) -> Result<journal::Writer, StreamError> {
    disk(move || {
        writer.append(&bytes)?;
        Ok(writer)
    })
    .await
}

#[derive(Debug, PartialEq, Eq)]
enum State {
    Active,
    Waiting,
    Unverified,
    Exited(Option<i32>),
    Replaced(Option<i32>),
}

async fn probe(service: &Service, run: Run, target: &TerminalTarget) -> Result<State, StreamError> {
    if !target.active {
        return Ok(State::Exited(target.exit_code));
    }
    let known = match target.engine.inspect(&target.container_id).await {
        Ok(value) => value,
        Err(error) if error.is_not_found() => return reconcile(service, run, target).await,
        Err(_) => return Ok(State::Unverified),
    };
    if known.id != target.container_id
        || crate::reconcile::start_time(&known.state.started_at)
            .ok()
            .flatten()
            .as_deref()
            != Some(target.started_at.as_str())
    {
        return reconcile(service, run, target).await;
    }
    if known.state.restarting || known.state.paused {
        return Ok(State::Waiting);
    }
    if known.state.running
        && !known.state.dead
        && known.tty
        && known.open_stdin
        && !known.stdin_once
    {
        return Ok(State::Active);
    }
    if !known.state.running && matches!(known.state.status.as_str(), "exited" | "dead") {
        return Ok(State::Exited(i32::try_from(known.state.exit_code).ok()));
    }
    Ok(State::Waiting)
}

async fn reconcile(
    service: &Service,
    run: Run,
    target: &TerminalTarget,
) -> Result<State, StreamError> {
    match service.terminal_target(run.instance, run.id).await {
        Ok(old)
            if !old.active
                && old.container_id == target.container_id
                && old.started_at == target.started_at =>
        {
            Ok(State::Replaced(old.exit_code))
        }
        Ok(_) => Ok(State::Unverified),
        Err(fault) => {
            let error = fault.into_stream();
            if error.code == super::StreamCode::Unavailable {
                Ok(State::Unverified)
            } else {
                Err(error)
            }
        }
    }
}
