//! 后台监督器：随 Agent 自启动开启 autoStart 的实例，并对开启 crashRestart
//! 的实例按退出代次判定崩溃重启。不使用 Docker 原生 RestartPolicy，
//! 一切启动都走 `start_internal`（复用容器创建+启动核心路径）。
use crate::{
    events::{self, CrashDecision, EventRecord},
    model::{Fault, Run, State},
    reconcile::{Service, writable},
};
use std::{sync::Arc, time::Duration};
use tokio::time::{sleep, timeout};
use uuid::Uuid;

const POLL: Duration = Duration::from_secs(3);
/// 崩溃重启与自启动延迟上限：超过它视为任务卡死，只记录失败而不无限等待。
const ACTION_BUDGET: Duration = Duration::from_secs(360);

pub(crate) fn spawn(service: Arc<Service>, boot_id: String) {
    let boot_id = boot_id.trim().to_owned();
    if !boot_id.is_empty() {
        let boot_service = Arc::clone(&service);
        tokio::spawn(async move {
            trigger_agent_boot(&boot_service, &boot_id).await;
        });
    }
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(POLL);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        ticker.tick().await; // 第一次 tick 立即返回，跳过。
        loop {
            ticker.tick().await;
            crate::steam_helper::minecraft::recover(&service).await;
            if let Err(error) = supervise_once(&service).await {
                eprintln!("WARN process.docker 崩溃重启巡检失败：{}", error.message);
            }
        }
    });
}

/// Worker 在 Agent 启动后传入本次 boot_id；同一标识只触发一轮自启动，
/// 去重标识先于任何启动动作持久化，回执丢失后也不会重复启动。
pub(crate) async fn trigger_agent_boot(service: &Arc<Service>, boot_id: &str) {
    let candidates: Vec<Uuid> = {
        let Ok(guard) = service.store.lock() else {
            return;
        };
        let mut data = match guard.read() {
            Ok(data) => data,
            Err(_) => return,
        };
        if writable(&data).is_err() || data.last_autostart_boot_id.as_deref() == Some(boot_id) {
            return;
        }
        let candidates: Vec<Uuid> = data
            .instances
            .values()
            .filter(|entry| entry.events.auto_start.enabled)
            .map(|entry| entry.instance.instance_id)
            .collect();
        data.last_autostart_boot_id = Some(boot_id.to_owned());
        if guard.write(&data).is_err() {
            eprintln!("WARN process.docker 自启动去重标识未能持久化，可能重复自启动");
        }
        candidates
    };
    let mut tasks = tokio::task::JoinSet::new();
    for id in candidates {
        let service = Arc::clone(service);
        tasks.spawn(async move {
            auto_start_instance(&service, id).await;
        });
    }
    while tasks.join_next().await.is_some() {}
}

/// 自启动单个实例：按策略延迟后复核代数、退役、在途操作、策略与最新状态再启动。
async fn auto_start_instance(service: &Arc<Service>, id: Uuid) {
    let delay = {
        let Ok(guard) = service.store.lock() else {
            return;
        };
        let Ok(data) = guard.read() else {
            return;
        };
        let Some(entry) = data.instances.get(&id) else {
            return;
        };
        Duration::from_secs(u64::from(entry.events.auto_start.delay_seconds))
    };
    let epoch = service.bump_schedule(id);
    if !delay.is_zero() {
        sleep(delay).await;
    }
    let verified = verify_stopped(service, id, epoch).await;
    let outcome = match verified {
        Verified::Start => Some(timeout(ACTION_BUDGET, service.start_internal(id, true)).await),
        Verified::Skipped(record) => {
            write_event(service, id, record);
            None
        }
        Verified::Gone => None,
    };
    let Some(outcome) = outcome else {
        return;
    };
    let (text, kind) = match outcome {
        Ok(Ok(_)) => ("Agent 启动后已自动启动".to_owned(), "started"),
        Ok(Err(error)) => (
            format!("Agent 启动后自动启动失败：{}", error.message),
            "failed",
        ),
        Err(_) => ("Agent 启动后自动启动超时，结果未知".to_owned(), "failed"),
    };
    write_event(service, id, events::auto_start_record(kind, text));
}

enum Verified {
    Start,
    Skipped(EventRecord),
    Gone,
}

/// 延迟后的复核：标记策略仍然开启、没有在途操作，并核实最新状态允许启动。
async fn verify_stopped(service: &Arc<Service>, id: Uuid, epoch: u64) -> Verified {
    let Ok(guard) = service.store.lock() else {
        return Verified::Gone;
    };
    let mut data = match guard.read() {
        Ok(data) => data,
        Err(_) => return Verified::Gone,
    };
    let ready = service.schedule_epoch(id) == epoch
        && writable(&data).is_ok()
        && data
            .instances
            .get(&id)
            .is_some_and(|entry| entry.events.auto_start.enabled)
        && data.pending_for(id).is_none();
    if !ready {
        return Verified::Gone;
    }
    // 先用 Engine 核实最新状态；Engine 不可达时视为状态未知，不盲目启动。
    if let Err(error) = async {
        let (engine, _) = service.engine(&data).await?;
        service
            .refresh(&engine, &guard, &mut data, id)
            .await
            .map(|_| ())
    }
    .await
    {
        return Verified::Skipped(events::auto_start_record(
            "skipped",
            format!("实例当前状态未知，未自动启动：{}", error.message),
        ));
    }
    let state = data
        .instances
        .get(&id)
        .map(|entry| entry.instance.state)
        .unwrap_or(State::Unknown);
    match state {
        State::Stopped | State::Exited => Verified::Start,
        State::Unknown => Verified::Skipped(events::auto_start_record(
            "skipped",
            "实例当前状态未知，未自动启动".into(),
        )),
        _ => Verified::Skipped(events::auto_start_record(
            "skipped",
            "实例已在运行或有在途操作，未重复启动".into(),
        )),
    }
}

/// 巡检一轮：只有存在开启 crashRestart 且已有容器绑定的实例时才连接 Engine。
async fn supervise_once(service: &Arc<Service>) -> Result<(), Fault> {
    let guard = service.store.lock()?;
    let mut data = guard.read()?;
    if data.retiring {
        return Ok(());
    }
    let watched: Vec<Uuid> = data
        .instances
        .values()
        .filter(|entry| entry.events.crash_restart.enabled && entry.binding.is_some())
        .map(|entry| entry.instance.instance_id)
        .collect();
    if watched.is_empty() {
        return Ok(());
    }
    let (engine, _) = service.engine(&data).await?;
    for id in watched {
        if data.pending_for(id).is_some() {
            continue;
        }
        if service
            .refresh(&engine, &guard, &mut data, id)
            .await
            .is_err()
        {
            continue;
        }
        let Some(entry) = data.instances.get(&id) else {
            continue;
        };
        if entry.instance.state != State::Exited {
            continue;
        }
        let Some(run) = entry.instance.run.as_ref() else {
            continue;
        };
        if entry.manual_stop_run_id == Some(run.run_id)
            || entry.last_handled_crash_run_id == Some(run.run_id)
            || data.pending_for(id).is_some()
        {
            continue;
        }
        let crashed = run.clone();
        let policy = entry.events.crash_restart.clone();
        let runtime_state = entry.event_state.clone();
        data.instances
            .get_mut(&id)
            .expect("已核验实例")
            .last_handled_crash_run_id = Some(crashed.run_id);
        let now = events::now_ms();
        let decision =
            events::evaluate_crash(&policy, &runtime_state, &crashed, crashed.oom_killed, now);
        let scheduled = match decision {
            CrashDecision::Ignore => None,
            CrashDecision::CircuitOpen { retries, reason } => {
                let entry = data.instances.get_mut(&id).expect("已核验实例");
                entry.event_state.circuit_open = true;
                entry.event_state.circuit_reason = Some(reason.clone());
                entry.event_state.pending_restart_at_ms = None;
                entry.event_state.last_event = Some(events::crash_record(
                    retries,
                    &crashed,
                    "circuit_open",
                    reason,
                ));
                None
            }
            CrashDecision::ScheduleRestart {
                attempt,
                delay_seconds,
            } => {
                let epoch = service.bump_schedule(id);
                let entry = data.instances.get_mut(&id).expect("已核验实例");
                entry.event_state.pending_restart_at_ms =
                    Some(now + u64::from(delay_seconds) * 1000);
                Some((
                    epoch,
                    attempt,
                    Duration::from_secs(u64::from(delay_seconds)),
                ))
            }
        };
        guard
            .write(&data)
            .map_err(|e| Fault::unknown(e.to_string()))?;
        if let Some((epoch, attempt, delay)) = scheduled {
            let service = Arc::clone(service);
            tokio::spawn(async move {
                crash_restart(service, id, crashed, epoch, attempt, delay).await;
            });
        }
    }
    Ok(())
}

/// 延迟后复核代数、退役、在途操作、策略与最新状态，再内部启动并回写事件结果。
async fn crash_restart(
    service: Arc<Service>,
    id: Uuid,
    crashed: Run,
    epoch: u64,
    attempt: u32,
    delay: Duration,
) {
    sleep(delay).await;
    let ready = {
        let Ok(guard) = service.store.lock() else {
            return;
        };
        let mut data = match guard.read() {
            Ok(data) => data,
            Err(_) => return,
        };
        let ready = service.schedule_epoch(id) == epoch
            && writable(&data).is_ok()
            && data.pending_for(id).is_none()
            && data.instances.get(&id).is_some_and(|entry| {
                entry.events.crash_restart.enabled
                    && entry.instance.state == State::Exited
                    && entry
                        .instance
                        .run
                        .as_ref()
                        .is_some_and(|run| run.run_id == crashed.run_id)
                    && entry.manual_stop_run_id != Some(crashed.run_id)
            });
        if !ready {
            return;
        }
        data.instances
            .get_mut(&id)
            .expect("已核验实例")
            .event_state
            .pending_restart_at_ms = None;
        guard.write(&data).is_ok()
    };
    if !ready {
        return;
    }
    let outcome = timeout(ACTION_BUDGET, service.start_internal(id, false)).await;
    let (record, retries) = match outcome {
        Ok(Ok(_)) => (
            events::crash_record(
                attempt,
                &crashed,
                "restarted",
                format!("异常退出后第 {attempt} 次自动重启已启动"),
            ),
            attempt,
        ),
        Ok(Err(error)) => (
            events::crash_record(
                attempt,
                &crashed,
                "failed",
                format!("异常退出后第 {attempt} 次自动重启失败：{}", error.message),
            ),
            attempt,
        ),
        Err(_) => (
            events::crash_record(attempt, &crashed, "failed", "自动重启超时，结果未知".into()),
            attempt,
        ),
    };
    // 先登记本次次数再放行下一轮巡检：下一代若立即退出，会按更新后的次数判定。
    if let Ok(guard) = service.store.lock()
        && let Ok(mut data) = guard.read()
    {
        if let Some(entry) = data.instances.get_mut(&id) {
            entry.event_state.crash_retries = retries;
            entry.event_state.circuit_open = false;
            entry.event_state.circuit_reason = None;
            entry.event_state.pending_restart_at_ms = None;
            entry.event_state.last_event = Some(record);
        }
        let _ = guard.write(&data);
    }
}

/// 后台调度没有调用方可回执：事件状态写盘失败时保留内存中的最新判定并告警，
/// 下一次成功提交会一并落盘。
fn write_event(service: &Arc<Service>, id: Uuid, record: EventRecord) {
    if let Ok(guard) = service.store.lock()
        && let Ok(mut data) = guard.read()
    {
        if let Some(entry) = data.instances.get_mut(&id) {
            entry.event_state.last_event = Some(record);
        }
        if let Err(error) = guard.write(&data) {
            eprintln!("WARN process.docker 实例 {id} 的事件状态未能持久化：{error}");
        }
    }
}

#[cfg(test)]
#[path = "tests_events.rs"]
mod tests_events;
