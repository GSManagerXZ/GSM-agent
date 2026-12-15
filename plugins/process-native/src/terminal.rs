mod stream;
#[cfg(test)]
mod tests;

use crate::{
    PLUGIN_ID, model,
    wire::{Answer, Fault},
};
use gsm_pty_runtime::{CreateSpec, ExitInfo, OutputChunk, RunRef, RunState, Session};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    path::Path,
    sync::{Arc, Mutex},
};
use uuid::Uuid;

pub(crate) use stream::serve;

pub(crate) const DEFAULT_COLS: u16 = 80;
pub(crate) const DEFAULT_ROWS: u16 = 24;
const COMPLETED_TO_KEEP: usize = 16;
const READ_LIMIT: usize = 32 * 1024;

pub(crate) struct Terminals(Mutex<BTreeMap<Uuid, Arc<Session>>>);

impl Default for Terminals {
    fn default() -> Self {
        Self(Mutex::new(BTreeMap::new()))
    }
}

impl Terminals {
    pub(crate) fn start(
        &self,
        instance: Uuid,
        run: Uuid,
        operation_key: Uuid,
        config: &model::Config,
        default_dir: &Path,
        cols: u16,
        rows: u16,
    ) -> anyhow::Result<Arc<Session>> {
        let cwd = crate::platform::cwd(config, default_dir)?;
        let cwd = cwd
            .to_str()
            .ok_or_else(|| anyhow::anyhow!("PTY 工作目录不能表示为 UTF-8"))?;
        let java = config.java(default_dir)?;
        let overrides = java.as_ref().map(|j| j.overrides());
        let program = match &java {
            Some(j) => j
                .program(&config.program)
                .into_os_string()
                .into_string()
                .map_err(|_| anyhow::anyhow!("JDK 程序路径不能表示为 UTF-8"))?,
            None => config.program.clone(),
        };
        let session = Session::spawn_bound_with_env(
            &CreateSpec {
                operation_key,
                program,
                args: config.args.clone(),
                cwd: Some(cwd.to_string()),
                cols,
                rows,
            },
            reference(instance, run),
            overrides.as_ref().map_or(&[], |o| o.as_slice()),
        )?;
        let mut entries = self.0.lock().unwrap();
        entries.insert(run, session.clone());
        let mut dead: Vec<_> = entries
            .iter()
            .filter_map(|(id, session)| {
                (!session.is_live()).then(|| (session.info().started_at_unix_ms, *id))
            })
            .collect();
        dead.sort();
        let reclaim = dead.len().saturating_sub(COMPLETED_TO_KEEP);
        for (_, id) in dead.into_iter().take(reclaim) {
            entries.remove(&id);
        }
        Ok(session)
    }

    pub(crate) fn session(&self, target: &RunRef) -> Result<Arc<Session>, Fault> {
        validate_reference(target)?;
        self.0
            .lock()
            .unwrap()
            .get(&target.run_id)
            .filter(|value| value.info().run == *target)
            .cloned()
            .ok_or_else(|| Fault::missing("未找到该实例的精确 PTY 运行代次"))
    }

    pub(crate) fn dispatch(&self, operation: Operation) -> Answer {
        let session = self.session(&operation.target)?;
        let sub = operation.subscription_id;
        if sub.is_nil() {
            return Err(Fault::invalid("终端订阅 ID 不能为空"));
        }
        let reply = match operation.call {
            Call::Subscribe { after_seq } => {
                let (first, next, gap) = session.subscribe_retained(sub, after_seq);
                Reply::Window { first, next, gap }
            }
            Call::Read { after_seq } => {
                if !session.has_subscription(sub) {
                    return Err(Fault::unavailable("终端订阅已过期"));
                }
                // 先取得读泵的完成标志，再取输出；不能用新 EOF 结束旧快照。
                let drained = session.output_drained();
                let unavailable = session.output_drain_unavailable();
                let (first, next, gap, chunks) = session.output_after(after_seq, READ_LIMIT);
                let sent = chunks.last().map_or(after_seq, |chunk| chunk.seq);
                let mut exited = None;
                if (drained || unavailable) && sent.saturating_add(1) == next {
                    // 故障不能吞掉最后一页。先交付可读内容，下一次空读再报错。
                    let info = session.info();
                    if unavailable {
                        if chunks.is_empty() {
                            return Err(Fault::unavailable(
                                "PTY 尾部输出无法确认完整，请按原代次重连核对",
                            ));
                        }
                    } else if let Some(error) = session.wait_error() {
                        if chunks.is_empty() {
                            return Err(Fault::unknown(format!(
                                "无法确认 PTY 退出：{error}，请核对原运行"
                            )));
                        }
                    } else {
                        exited = info.exit;
                    }
                }
                Reply::Output {
                    first,
                    next,
                    gap,
                    chunks,
                    exited,
                }
            }
            Call::KeepAlive => {
                session.keep_alive(sub).map_err(application_error)?;
                Reply::Done
            }
            Call::Detach => {
                session.detach(sub).map_err(application_error)?;
                Reply::Done
            }
            Call::Input { input_id, bytes } => {
                if !session.info().state.is_live() {
                    return Err(Fault::unavailable("PTY 已结束，仅可回看输出，不能发送输入"));
                }
                if input_id.is_nil() || !(1..=READ_LIMIT).contains(&bytes.len()) {
                    return Err(Fault::invalid("终端输入标识或字节数无效"));
                }
                let count = session
                    .write_input(sub, input_id, &bytes)
                    .map_err(application_error)?;
                Reply::Input { input_id, count }
            }
            Call::Resize { cols, rows } => {
                let resize = if !session.info().state.is_live() {
                    Err(anyhow::anyhow!("PTY 已结束，仅可回看输出，不能调整尺寸"))
                } else if (1..=gsm_pty_runtime::MAX_COLS).contains(&cols)
                    && (1..=gsm_pty_runtime::MAX_ROWS).contains(&rows)
                {
                    session.resize_for_subscription(sub, cols, rows)
                } else {
                    Err(anyhow::anyhow!("终端尺寸超出支持范围"))
                };
                let (applied, cols, rows, error) = match resize {
                    Ok((cols, rows)) => (true, cols, rows, None),
                    Err(error) => {
                        let info = session.info();
                        (false, info.cols, info.rows, Some(error.to_string()))
                    }
                };
                Reply::Size {
                    applied,
                    cols,
                    rows,
                    error,
                }
            }
        };
        serde_json::to_value(reply).map_err(Fault::internal)
    }
}

pub(crate) fn reference(instance: Uuid, run: Uuid) -> RunRef {
    RunRef {
        instance_id: format!("{PLUGIN_ID}:{instance}"),
        run_id: run,
    }
}

fn validate_reference(target: &RunRef) -> Result<(), Fault> {
    let Some((provider, instance)) = target.instance_id.split_once(':') else {
        return Err(Fault::invalid("终端运行标识缺少提供方"));
    };
    if provider != PLUGIN_ID || target.run_id.is_nil() || Uuid::parse_str(instance).is_err() {
        return Err(Fault::invalid("终端运行标识不是本插件的实例/代次"));
    }
    Ok(())
}

fn application_error(error: anyhow::Error) -> Fault {
    Fault::unavailable(format!("终端操作未完成：{error:#}"))
}

pub(crate) fn state(state: RunState) -> model::State {
    match state {
        RunState::Running => model::State::Running,
        RunState::Stopping => model::State::Stopping,
        RunState::Exited => model::State::Exited,
        RunState::Stopped => model::State::Stopped,
    }
}

#[derive(Deserialize, Serialize)]
pub(crate) struct Operation {
    pub target: RunRef,
    pub subscription_id: Uuid,
    pub call: Call,
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum Call {
    Subscribe { after_seq: u64 },
    Read { after_seq: u64 },
    KeepAlive,
    Detach,
    Input { input_id: Uuid, bytes: Vec<u8> },
    Resize { cols: u16, rows: u16 },
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum Reply {
    Window {
        first: u64,
        next: u64,
        gap: bool,
    },
    Output {
        first: u64,
        next: u64,
        gap: bool,
        chunks: Vec<OutputChunk>,
        exited: Option<ExitInfo>,
    },
    Done,
    Input {
        input_id: Uuid,
        count: usize,
    },
    Size {
        applied: bool,
        cols: u16,
        rows: u16,
        error: Option<String>,
    },
}
