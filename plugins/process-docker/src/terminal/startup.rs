//! 同一次预附着跨过 start 回执和代次核对；未获证实的字节只在内存中存在。
#[cfg(test)]
mod tests;

use super::{
    Journal, Service, StreamError,
    capture::{PROBE, TAIL, append},
    disk,
    journal::{self, CHUNK, WINDOW},
};
use crate::{
    engine::{AttachStream, ContainerInspect, Engine},
    launch_events::{self, Event},
    model::{Run, State},
    reconcile::start_time,
};
use std::{
    collections::VecDeque,
    future::Future,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::{
    io::AsyncReadExt,
    time::{Instant, sleep, sleep_until, timeout},
};
use uuid::Uuid;

const BUDGET: Duration = Duration::from_secs(2);
const CAPACITY: usize = CHUNK * WINDOW as usize;

fn now() -> Option<u64> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()?
        .as_nanos()
        .try_into()
        .ok()
}

struct Proof {
    since: u64,
    anchor: u64,
    before: u64,
    clock: Instant,
}

#[derive(Default)]
pub(crate) struct Startup {
    proof: Option<Proof>,
    socket: Option<AttachStream>,
    bytes: VecDeque<u8>,
    overflow: bool,
    failed: bool,
}

impl Startup {
    pub(crate) async fn prepare(engine: &Engine, old: &ContainerInspect) -> Self {
        let ready = timeout(BUDGET, async {
            let clock = Instant::now();
            let since = now()?;
            let socket = engine.attach(&old.id, false).await.ok()?;
            // 101 可能先于 attach 事件落入 Engine 历史；只短等事件，不重附着。
            let mut events = engine.launch_events(&old.id, since, now()?).await.ok()?;
            if events.is_empty() {
                sleep(Duration::from_millis(20)).await;
                events = engine.launch_events(&old.id, since, now()?).await.ok()?;
            }
            let [Event::Attach(anchor)] = events.as_slice() else {
                return None;
            };
            let check = engine.inspect(&old.id).await.ok()?;
            if check.labels != old.labels
                || !check.tty
                || !check.open_stdin
                || check.stdin_once
                || check.auto_remove
                || check.state.status != old.state.status
                || !matches!(check.state.status.as_str(), "exited" | "created")
                || check.state.dead
                || crate::reconcile::active(&check)
                || check.state.started_at != old.state.started_at
                || check.state.finished_at != old.state.finished_at
            {
                return None;
            }
            Some((
                socket,
                Proof {
                    since,
                    anchor: *anchor,
                    before: now()?,
                    clock,
                },
            ))
        })
        .await;
        match ready {
            Ok(Some((socket, proof))) => Self {
                socket: Some(socket),
                proof: Some(proof),
                ..Self::default()
            },
            _ => {
                eprintln!(
                    "WARN process.docker 未确认启动前的只读附着或事件锚点，仍按原请求启动，终端将提示缺口"
                );
                Self::default()
            }
        }
    }

    // 写盘或 Engine 响应慢时继续排空，只保留一个窗口，不能让慢订阅反压游戏。
    async fn read(&mut self) {
        let Some(socket) = &mut self.socket else {
            return std::future::pending().await;
        };
        let mut buffer = [0; CHUNK];
        match socket.read(&mut buffer).await {
            Ok(0) => self.socket = None,
            Ok(n) => {
                let discard = (self.bytes.len() + n).saturating_sub(CAPACITY);
                if discard > 0 {
                    self.bytes.drain(..discard);
                    self.overflow = true;
                }
                self.bytes.extend(&buffer[..n]);
            }
            Err(_) => {
                self.socket = None;
                self.failed = true;
            }
        }
    }

    pub(crate) async fn during<T>(&mut self, operation: impl Future<Output = T>) -> T {
        tokio::pin!(operation);
        loop {
            tokio::select! {
                biased;
                result = &mut operation => return result,
                () = self.read() => (),
            }
        }
    }

    pub(crate) async fn handoff(
        mut self,
        service: &Service,
        guard: &crate::store::Guard,
        engine: &Engine,
        instance: Uuid,
        run: &Run,
    ) {
        let Some(proof) = self.proof.take() else {
            return;
        };
        let log = Journal::new(service.terminal_dir(), instance, run.run_id);
        let claim = self
            .during(timeout(BUDGET, async {
                let until = now()?;
                let elapsed = Duration::from_nanos(until.checked_sub(proof.since)?);
                if elapsed.abs_diff(proof.clock.elapsed()) > Duration::from_millis(100) {
                    return None;
                }
                let events = engine
                    .launch_events(&run.container_id, proof.since, until)
                    .await
                    .ok()?;
                let started = chrono::DateTime::parse_from_rfc3339(&run.started_at)
                    .ok()?
                    .timestamp_nanos_opt()?
                    .try_into()
                    .ok()?;
                if !launch_events::confirmed(
                    &events,
                    proof.anchor,
                    proof.before,
                    started,
                    run.state == State::Exited,
                ) {
                    return None;
                }
                engine.check_identity().await.ok()?;
                let log = log.clone();
                let lock = guard.hold_lock().ok()?;
                disk(move || {
                    let _lock = lock;
                    log.claim()
                })
                .await
                .ok()?
                .filter(|w| w.empty() && !w.sealed())
            }))
            .await;
        let Ok(Some(writer)) = claim else {
            eprintln!(
                "WARN process.docker 代次 {} 的启动事件或日志写者未能确认，已丢弃暂存输出，按原代次订阅核对缺口",
                run.run_id
            );
            return;
        };
        let engine = engine.clone();
        let run = run.clone();
        // 仅持有该代次的只读流，不持有 Service / 操作锁。Worker 退出时 JoinSet 一并取消。
        let mut tasks = service.captures.lock().expect("终端采集集合");
        while let Some(result) = tasks.try_join_next() {
            if let Err(error) = result {
                eprintln!(
                    "WARN process.docker 先前的终端采集异常退出：{error}，可按原代次重新订阅"
                );
            }
        }
        tasks.spawn(async move {
            if let Err(error) = self.follow(&engine, &run, log, writer).await {
                eprintln!(
                    "WARN process.docker 代次 {} 采集终止：{}，请重新订阅核对缺口",
                    run.run_id, error.message
                );
            }
        });
    }

    async fn follow(
        mut self,
        engine: &Engine,
        run: &Run,
        log: Journal,
        mut writer: journal::Writer,
    ) -> Result<(), StreamError> {
        let mut exit = (run.state == State::Exited).then_some(run.exit_code);
        let mut live = if exit.is_none() && self.socket.is_some() {
            Some(self.during(disk(move || log.publish_live())).await?)
        } else {
            None
        };
        let mut check = Instant::now() + PROBE;
        let mut deadline = None;
        loop {
            if exit.is_some() || self.socket.is_none() {
                drop(live.take());
                let end = *deadline.get_or_insert_with(|| Instant::now() + TAIL);
                if Instant::now() >= end && (exit.is_none() || self.socket.is_some()) {
                    self.socket = None;
                    self.failed = true;
                }
            }
            if exit.is_none()
                && !self.failed
                && (Instant::now() >= check || (self.socket.is_none() && self.bytes.is_empty()))
            {
                // EOF 不是退出证明；同一 socket 绝不转接到后继代次。
                let observed = self
                    .during(timeout(BUDGET, engine.inspect(&run.container_id)))
                    .await;
                match observed {
                    Ok(Ok(hit))
                        if !hit.state.restarting
                            && !hit.state.dead
                            && start_time(&hit.state.started_at).ok().flatten().as_ref()
                                == Some(&run.started_at) =>
                    {
                        if !hit.state.running && hit.state.status == "exited" {
                            exit = Some(i32::try_from(hit.state.exit_code).ok());
                            continue;
                        } else if self.socket.is_none() {
                            sleep(super::POLL).await;
                        }
                    }
                    _ => {
                        self.socket = None;
                        self.failed = true;
                    }
                }
                check = Instant::now() + PROBE;
            }
            let chunk = if std::mem::take(&mut self.overflow) {
                Vec::new()
            } else if !self.bytes.is_empty() {
                self.bytes.drain(..CHUNK.min(self.bytes.len())).collect()
            } else if self.socket.is_none() {
                if !self.failed && exit.is_none() {
                    continue;
                }
                // GTJ1 不允许空窗口直接封口；无可见字节时保守提示缺口。
                if self.failed || writer.empty() {
                    writer = append(writer, Vec::new()).await?;
                }
                if let Some(code) = exit {
                    disk(move || writer.finish(code)).await?;
                }
                return Ok(());
            } else {
                tokio::select! {
                    ()=sleep_until(deadline.unwrap_or(check))=>(),
                    ()=self.read()=>(),
                }
                continue;
            };
            writer = self.during(append(writer, chunk)).await?;
        }
    }
}
