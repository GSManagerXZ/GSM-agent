use super::Cancellation;
use gsm_plugin_sdk::{Object, TaskError, TaskErrorCode, TaskSnapshot, TaskState};
use rusqlite::{Connection, OptionalExtension, Row, TransactionBehavior, params};
use std::collections::HashMap;
use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    thread::{self, JoinHandle},
    time::{SystemTime, UNIX_EPOCH},
};
use tokio::sync::{mpsc, oneshot};
use uuid::Uuid;

#[cfg(test)]
#[path = "store_tests.rs"]
mod tests;

pub const MAX_TASK_PAYLOAD: usize = 256 * 1024;
const MAX_PENDING_TASKS: i64 = 1024;
const COMMAND_CAPACITY: usize = 32;
const SCHEMA_VERSION: i64 = 1;
const APPLICATION_ID: i64 = 0x4753_4d54;
const SCHEMA: &str = include_str!("store.sql");
const RECOVERY_ERROR: &str = "节点已重启，任务可能已派发，结果未知；不要自动重放";
const OUTPUT_LIMIT_ERROR: &str = "任务已派发，但输出超过存储大小上限，无法记录结果；不要自动重放";
const SNAPSHOT_COLUMNS: &str = "task_id, plugin_id, action, request_id, state, created_at_ms, updated_at_ms, COALESCE(execution_version, plugin_version), generation, output, error";
const FIRST_ELIGIBLE: &str = "SELECT rowid FROM tasks INDEXED BY tasks_claim_idx
    WHERE state = 'queued' AND plugin_id = ?1 AND package_digest = ?2 AND action = ?3
    ORDER BY rowid LIMIT 1";

#[derive(Clone, Debug)]
pub struct Target {
    pub plugin_id: String,
    pub digest: String,
    pub version: String,
    pub generation: u64,
    pub actions: Vec<String>,
    pub cooperative_actions: Vec<String>,
}

#[derive(Debug)]
pub struct Claimed {
    pub snapshot: TaskSnapshot,
    pub target: Target,
    pub input: Object,
    pub(crate) cancellation: Option<Cancellation>,
}

#[derive(Clone)]
pub struct TaskStore {
    sender: mpsc::Sender<Command>,
    worker: Arc<Mutex<Worker>>,
}

type StoreResult<T> = Result<T, TaskError>;
type Executions = HashMap<String, Cancellation>;
type Operation = Box<dyn FnOnce(&mut Connection, &mut Executions) + Send>;

enum Command {
    Run(Operation),
    Close,
}

enum Worker {
    Running(JoinHandle<Result<(), String>>),
    Exited(Result<(), String>),
}

impl Worker {
    fn join(&mut self) -> StoreResult<()> {
        if let Self::Running(_) = self {
            let Self::Running(thread) = std::mem::replace(self, Self::Exited(Ok(()))) else {
                unreachable!();
            };
            let result = thread
                .join()
                .unwrap_or_else(|_| Err("任务存储线程异常退出".into()));
            *self = Self::Exited(result);
        }
        match self {
            Self::Exited(result) => result
                .clone()
                .map_err(|message| err(TaskErrorCode::Internal, message)),
            Self::Running(_) => unreachable!(),
        }
    }
}

impl TaskStore {
    pub async fn open(path: PathBuf) -> StoreResult<Self> {
        let (sender, mut receiver) = mpsc::channel(COMMAND_CAPACITY);
        let (ready, started) = oneshot::channel();
        let thread = thread::Builder::new()
            .name("gsm-task-store".into())
            .spawn(move || {
                let mut connection = match open_database(&path) {
                    Ok(connection) => connection,
                    Err(error) => {
                        let _ = ready.send(Err(error));
                        return Ok(());
                    }
                };
                let mut executions = Executions::new();
                if ready.send(Ok(())).is_ok() {
                    while let Some(command) = receiver.blocking_recv() {
                        match command {
                            Command::Run(operation) => operation(&mut connection, &mut executions),
                            Command::Close => break,
                        }
                    }
                }
                drop(receiver);
                connection
                    .close()
                    .map_err(|(_, error)| format!("关闭任务数据库失败：{error}"))
            })
            .map_err(|error| {
                err(
                    TaskErrorCode::Unavailable,
                    format!("启动任务存储线程失败：{error}"),
                )
            })?;
        let store = Self {
            sender,
            worker: Arc::new(Mutex::new(Worker::Running(thread))),
        };
        match started.await {
            Ok(Ok(())) => Ok(store),
            result => {
                // 启动失败时先等连接和线程退出，再把原错误交还租约持有者。
                let _ = store.close().await;
                match result {
                    Ok(Err(error)) => Err(error),
                    _ => Err(stopped()),
                }
            }
        }
    }

    /// 停止整个存储（包括其他克隆）；先处理已在关闭命令前排队的操作。
    pub async fn close(self) -> StoreResult<()> {
        let _ = self.sender.send(Command::Close).await;
        let worker = self.worker;
        tokio::task::spawn_blocking(move || {
            worker
                .lock()
                .map_err(|_| err(TaskErrorCode::Internal, "任务存储线程状态不可用"))?
                .join()
        })
        .await
        .map_err(|error| {
            err(
                TaskErrorCode::Internal,
                format!("等待任务存储线程退出失败：{error}"),
            )
        })?
    }

    pub async fn submit(
        &self,
        target: Target,
        action: String,
        request_id: String,
        input: Object,
    ) -> StoreResult<TaskSnapshot> {
        self.call(move |db| insert_or_replay(db, target, action, request_id, input))
            .await
    }

    pub async fn get(&self, task_id: String, owner: Option<String>) -> StoreResult<TaskSnapshot> {
        self.with_executions(move |db, active| {
            get_owned(db, &task_id, owner.as_deref()).map(|snapshot| annotate(snapshot, active))
        })
        .await
    }

    pub async fn get_by_key(
        &self,
        plugin_id: String,
        action: String,
        request_id: String,
    ) -> StoreResult<TaskSnapshot> {
        self.with_executions(move |db, active| {
            let rowid = key_rowid(db, &plugin_id, &action, &request_id)?.ok_or_else(not_found)?;
            snapshot_by_rowid(db, rowid).map(|snapshot| annotate(snapshot, active))
        })
        .await
    }

    /// 只检查既有任务；新任务仍必须调用 submit，并在同一提交事务内复查。
    pub async fn replay(
        &self,
        plugin_id: &str,
        action: &str,
        request_id: &str,
        input: &Object,
    ) -> StoreResult<Option<TaskSnapshot>> {
        let (plugin_id, action, request_id, input) = (
            plugin_id.to_owned(),
            action.to_owned(),
            request_id.to_owned(),
            input.clone(),
        );
        self.with_executions(move |db, active| {
            let Some(rowid) = key_rowid(db, &plugin_id, &action, &request_id)? else {
                return Ok(None);
            };
            if decode_input(&input_by_rowid(db, rowid)?)? != input {
                return Err(input_conflict());
            }
            snapshot_by_rowid(db, rowid).map(|snapshot| Some(annotate(snapshot, active)))
        })
        .await
    }

    pub async fn cancel(
        &self,
        task_id: String,
        owner: Option<String>,
    ) -> StoreResult<TaskSnapshot> {
        self.with_executions(move |db, active| cancel_task(db, active, task_id, owner))
            .await
    }

    /// 调度器必须等待领取回执；成功领取后须持久化终态，不应丢弃在途回执。
    pub async fn claim(&self, targets: Vec<Target>) -> StoreResult<Option<Claimed>> {
        self.dispatch(move |db, active, reply| {
            if reply.is_closed() {
                return;
            }
            let result = claim_first(db, targets);
            if let Ok(Some(claimed)) = &result
                && let Some(cancellation) = &claimed.cancellation
            {
                active.insert(claimed.snapshot.task_id.clone(), cancellation.clone());
            }
            if let Err(Ok(Some(claimed))) = reply.send(result) {
                active.remove(&claimed.snapshot.task_id);
                // 回执接收方已离开；保守记结果未知，不把已领取的任务重新入队。
                let _ = finish_running(
                    db,
                    &claimed.snapshot.task_id,
                    TaskState::OutcomeUnknown,
                    None,
                    Some("领取回执未送达，任务结果未知；不要自动重放".into()),
                );
            }
        })
        .await
    }

    /// 仅当调用方确认从未派发给 Worker 时使用；结果不明必须写 OutcomeUnknown。
    pub async fn release(&self, task_id: String) -> StoreResult<()> {
        self.with_executions(move |db, active| {
            if let Some(cancel) = active.get(&task_id).filter(|cancel| cancel.requested()) {
                finish_running(db, &task_id, TaskState::Cancelled, Some(cancelled_output(cancel)?), None)?;
                active.remove(&task_id);
                return Ok(());
            }
            let changed = db.execute("UPDATE tasks SET state = 'queued', generation = NULL, execution_version = NULL,
                updated_at_ms = MAX(updated_at_ms, ?1) WHERE task_id = ?2 AND state = 'running'", params![now_ms(), task_id])
                .map_err(|error| sqlite("退回未派发的任务", error))?;
            if changed == 0 {
                get_owned(db, &task_id, None)?;
                return Err(err(TaskErrorCode::FailedPrecondition, "只有运行中的未派发任务可退回排队"));
            }
            active.remove(&task_id);
            Ok(())
        }).await
    }

    pub async fn finish(
        &self,
        task_id: String,
        state: TaskState,
        output: Option<Object>,
        error: Option<String>,
    ) -> StoreResult<()> {
        if !is_finish_state(&state) {
            return Err(err(
                TaskErrorCode::FailedPrecondition,
                "任务只可从运行中进入成功、失败、取消或结果未知",
            ));
        }
        let (state, output, error) = match output.as_ref().map(encode_payload).transpose() {
            Ok(output) => {
                let error = error.map(|message| {
                    if message.len() > MAX_TASK_PAYLOAD {
                        "任务已派发，但错误详情超过存储大小上限，未保留详情".into()
                    } else {
                        message
                    }
                });
                (state, output, error)
            }
            Err(error) if matches!(error.code, TaskErrorCode::ResourceExhausted) => (
                TaskState::OutcomeUnknown,
                None,
                Some(OUTPUT_LIMIT_ERROR.into()),
            ),
            Err(_) => (
                TaskState::OutcomeUnknown,
                None,
                Some("任务已派发，但输出无法序列化，无法记录结果；不要自动重放".into()),
            ),
        };
        self.with_executions(move |db, active| {
            let output = if state == TaskState::Cancelled {
                let cancel = active
                    .get(&task_id)
                    .filter(|cancel| cancel.requested())
                    .ok_or_else(|| {
                        err(
                            TaskErrorCode::FailedPrecondition,
                            "没有匹配的协作取消请求，不能记录取消终态",
                        )
                    })?;
                Some(cancelled_output(cancel)?)
            } else {
                output
            };
            finish_running(db, &task_id, state, output, error)?;
            active.remove(&task_id);
            Ok(())
        })
        .await
    }

    pub(crate) async fn finish_handoff(
        &self,
        task_id: String,
        archive_sha256: String,
        applied: bool,
        output: Object,
        error: Option<String>,
    ) -> StoreResult<()> {
        use crate::package_maintenance::{APPLY, OWNER};
        let output = encode_payload(&output)?;
        self.call(move |db| {
            let task = get_owned(db, &task_id, Some(OWNER.into()))?;
            let input: Vec<u8> = db.query_row("SELECT input FROM tasks WHERE task_id = ?1", [&task_id], |row| row.get(0))
                .map_err(|e| sqlite("读取更新任务原始参数", e))?;
            if task.action != APPLY || decode_input(&input)?.get("archiveSha256").and_then(|v| v.as_str()) != Some(&archive_sha256) {
                return Err(err(TaskErrorCode::FailedPrecondition, "更新回执与持久任务不匹配"));
            }
            let state = if applied { TaskState::Succeeded } else { TaskState::Failed };
            if task.state == state {
                return Ok(()); // 上一次已经记录同一终态，只剩交接文件清理。
            }
            let state = if applied { "succeeded" } else { "failed" };
            let changed = db.execute(
                "UPDATE tasks SET state = ?1, output = ?2, error = ?3, updated_at_ms = MAX(updated_at_ms, ?4)
                 WHERE task_id = ?5 AND plugin_id = ?6 AND action = ?7 AND state IN ('running', 'outcome_unknown')",
                params![state, output, error, now_ms(), task_id, OWNER, APPLY],
            ).map_err(|e| sqlite("核对 Agent 更新终态", e))?;
            if changed == 0 {
                return Err(err(TaskErrorCode::FailedPrecondition, "原任务不等待更新回执"));
            }
            Ok(())
        }).await
    }

    async fn call<T: Send + 'static>(
        &self,
        operation: impl FnOnce(&mut Connection) -> StoreResult<T> + Send + 'static,
    ) -> StoreResult<T> {
        self.with_executions(move |db, _| operation(db)).await
    }

    async fn with_executions<T: Send + 'static>(
        &self,
        operation: impl FnOnce(&mut Connection, &mut Executions) -> StoreResult<T> + Send + 'static,
    ) -> StoreResult<T> {
        self.dispatch(move |db, active, reply| {
            let _ = reply.send(operation(db, active));
        })
        .await
    }

    async fn dispatch<T: Send + 'static>(
        &self,
        operation: impl FnOnce(&mut Connection, &mut Executions, oneshot::Sender<StoreResult<T>>)
        + Send
        + 'static,
    ) -> StoreResult<T> {
        let (reply, result) = oneshot::channel();
        self.sender
            .send(Command::Run(Box::new(move |db, active| {
                operation(db, active, reply)
            })))
            .await
            .map_err(|_| stopped())?;
        result.await.map_err(|_| stopped())?
    }
}

fn open_database(path: &Path) -> StoreResult<Connection> {
    let mut db = Connection::open(path).map_err(|error| sqlite("打开任务数据库", error))?;
    db.pragma_update(None, "synchronous", "FULL")
        .map_err(|error| sqlite("设置任务库同步级别", error))?;
    let sync: i64 = db
        .pragma_query_value(None, "synchronous", |row| row.get(0))
        .map_err(|error| sqlite("核验任务库同步级别", error))?;
    if sync != 2 {
        return Err(err(
            TaskErrorCode::Internal,
            format!("任务库未启用 FULL 同步（实际级别 {sync}）"),
        ));
    }
    // 版本检查、首版建库和 running 恢复同一事务；不迁移或覆盖陌生数据库。
    let tx = db
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|error| sqlite("启动任务数据库事务", error))?;
    let version: i64 = tx
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .map_err(|error| sqlite("读取任务库架构版本", error))?;
    let application_id: i64 = tx
        .pragma_query_value(None, "application_id", |row| row.get(0))
        .map_err(|error| sqlite("读取任务库标识", error))?;
    match (version, application_id) {
        (0, 0) => {
            let has_schema: bool = tx
                .query_row("SELECT EXISTS(SELECT 1 FROM sqlite_schema)", [], |row| {
                    row.get(0)
                })
                .map_err(|error| sqlite("确认初始任务库为空", error))?;
            if has_schema {
                return Err(err(
                    TaskErrorCode::FailedPrecondition,
                    "任务数据库含有未识别的架构，不会覆盖",
                ));
            }
            tx.execute_batch(SCHEMA)
                .map_err(|error| sqlite("创建任务数据库架构", error))?;
            tx.pragma_update(None, "application_id", APPLICATION_ID)
                .map_err(|error| sqlite("写入任务库标识", error))?;
            tx.pragma_update(None, "user_version", SCHEMA_VERSION)
                .map_err(|error| sqlite("写入任务库架构版本", error))?;
        }
        (SCHEMA_VERSION, APPLICATION_ID) => {}
        _ => {
            return Err(err(
                TaskErrorCode::FailedPrecondition,
                format!(
                    "不支持的任务库架构：版本 {version}，标识 {application_id}；需要版本 {SCHEMA_VERSION} 的任务数据库"
                ),
            ));
        }
    }
    tx.prepare(&format!(
        "SELECT {SNAPSHOT_COLUMNS}, input, package_digest FROM tasks LIMIT 0"
    ))
    .map_err(|error| sqlite("核验任务库表结构", error))?;
    tx.prepare(FIRST_ELIGIBLE)
        .map_err(|error| sqlite("核验任务领取索引", error))?;
    let handed_off = path
        .parent()
        .and_then(crate::package_maintenance::pending_handoff)
        .unwrap_or_default();
    tx.execute("UPDATE tasks SET state = 'outcome_unknown', updated_at_ms = MAX(updated_at_ms, ?1), error = ?2
                WHERE state = 'running' AND NOT (task_id = ?3 AND plugin_id = ?4 AND action = ?5)",
        params![now_ms(), RECOVERY_ERROR, handed_off, crate::package_maintenance::OWNER, crate::package_maintenance::APPLY])
        .map_err(|error| sqlite("恢复运行中的任务", error))?;
    tx.commit()
        .map_err(|error| sqlite("提交任务库启动事务", error))?;
    Ok(db)
}

fn key_rowid(
    db: &Connection,
    plugin_id: &str,
    action: &str,
    request_id: &str,
) -> StoreResult<Option<i64>> {
    db.query_row(
        "SELECT rowid FROM tasks WHERE plugin_id = ?1 AND action = ?2 AND request_id = ?3",
        params![plugin_id, action, request_id],
        |row| row.get(0),
    )
    .optional()
    .map_err(|error| sqlite("按请求键查询任务", error))
}

fn insert_or_replay(
    db: &mut Connection,
    target: Target,
    action: String,
    request_id: String,
    input: Object,
) -> StoreResult<TaskSnapshot> {
    let tx = db
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|error| sqlite("启动任务提交事务", error))?;
    if let Some(rowid) = key_rowid(&tx, &target.plugin_id, &action, &request_id)? {
        // 不比较摘要、版本或代次；输入按结构比较，避免 JSON 序列化次序影响幂等。
        if decode_input(&input_by_rowid(&tx, rowid)?)? != input {
            return Err(input_conflict());
        }
        return snapshot_by_rowid(&tx, rowid);
    }
    let input = encode_payload(&input)?;
    let pending: i64 = tx
        .query_row(
            "SELECT COUNT(*) FROM tasks WHERE state IN ('queued', 'running')",
            [],
            |row| row.get(0),
        )
        .map_err(|error| sqlite("统计未完成任务", error))?;
    if pending >= MAX_PENDING_TASKS {
        return Err(err(
            TaskErrorCode::ResourceExhausted,
            format!("未完成任务数已达上限 {MAX_PENDING_TASKS}"),
        ));
    }
    let stamp = now_ms();
    tx.execute("INSERT INTO tasks(task_id, plugin_id, package_digest, plugin_version, action, request_id,
                input, state, created_at_ms, updated_at_ms) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 'queued', ?8, ?8)",
        params![Uuid::new_v4().to_string(), target.plugin_id, target.digest, target.version, action, request_id, input, stamp])
        .map_err(|error| sqlite("写入排队任务", error))?;
    let snapshot = snapshot_by_rowid(&tx, tx.last_insert_rowid())?;
    tx.commit().map_err(|error| sqlite("提交排队任务", error))?;
    Ok(snapshot)
}

fn get_owned(db: &Connection, task_id: &str, owner: Option<&str>) -> StoreResult<TaskSnapshot> {
    db.query_row(&format!("SELECT {SNAPSHOT_COLUMNS} FROM tasks WHERE task_id = ?1 AND (?2 IS NULL OR plugin_id = ?2)"),
        params![task_id, owner], read_snapshot)
        .optional().map_err(|error| sqlite("查询任务", error))?.ok_or_else(not_found)
}

fn cancel_task(
    db: &mut Connection,
    active: &Executions,
    task_id: String,
    owner: Option<String>,
) -> StoreResult<TaskSnapshot> {
    let tx = db
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|error| sqlite("启动任务取消事务", error))?;
    let snapshot = get_owned(&tx, &task_id, owner.as_deref())?;
    match snapshot.state {
        TaskState::Cancelled => return Ok(snapshot),
        TaskState::Queued => {}
        TaskState::Running => {
            let cancel = matching_cancellation(&snapshot, active).ok_or_else(|| {
                err(
                    TaskErrorCode::FailedPrecondition,
                    "该运行中的动作未协商协作取消，只能取消排队任务",
                )
            })?;
            cancel.request();
            return Ok(annotate(snapshot, active));
        }
        _ => {
            return Err(err(
                TaskErrorCode::FailedPrecondition,
                "任务已结束，无法取消；请按实际终态处理",
            ));
        }
    }
    tx.execute("UPDATE tasks SET state = 'cancelled', updated_at_ms = MAX(updated_at_ms, ?1) WHERE task_id = ?2",
        params![now_ms(), task_id]).map_err(|error| sqlite("取消排队任务", error))?;
    let snapshot = get_owned(&tx, &task_id, owner.as_deref())?;
    tx.commit().map_err(|error| sqlite("提交任务取消", error))?;
    Ok(snapshot)
}

fn matching_cancellation<'a>(
    snapshot: &TaskSnapshot,
    active: &'a Executions,
) -> Option<&'a Cancellation> {
    active.get(&snapshot.task_id).filter(|cancel| {
        snapshot.state == TaskState::Running && snapshot.generation == Some(cancel.generation)
    })
}

fn annotate(mut snapshot: TaskSnapshot, active: &Executions) -> TaskSnapshot {
    snapshot.cancellation_requested =
        matching_cancellation(&snapshot, active).map(Cancellation::requested);
    snapshot
}

fn cancelled_output(cancel: &Cancellation) -> StoreResult<Vec<u8>> {
    encode_payload(&Object::from_iter([(
        "executionGeneration".into(),
        cancel.generation.to_string().into(),
    )]))
}

fn claim_first(db: &mut Connection, targets: Vec<Target>) -> StoreResult<Option<Claimed>> {
    if targets.is_empty() {
        return Ok(None);
    }
    let tx = db
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|error| sqlite("启动任务领取事务", error))?;
    let earliest = {
        let mut first = tx
            .prepare_cached(FIRST_ELIGIBLE)
            .map_err(|error| sqlite("准备任务领取查询", error))?;
        let mut earliest = None;
        // 每个就绪包和动作只取索引中的第一条；其他队列不会阻塞领取。
        for (index, target) in targets.iter().enumerate() {
            for action in &target.actions {
                let rowid = first
                    .query_row(params![target.plugin_id, target.digest, action], |row| {
                        row.get::<_, i64>(0)
                    })
                    .optional()
                    .map_err(|error| sqlite("查询最早可领取任务", error))?;
                if let Some(rowid) = rowid {
                    if earliest.is_none_or(|(current, _)| rowid < current) {
                        earliest = Some((rowid, index));
                    }
                }
            }
        }
        earliest
    };
    let Some((rowid, target_index)) = earliest else {
        return Ok(None);
    };
    let target = targets
        .into_iter()
        .nth(target_index)
        .expect("index from same targets");
    let input = decode_input(&input_by_rowid(&tx, rowid)?)?;
    tx.execute("UPDATE tasks SET state = 'running', updated_at_ms = MAX(updated_at_ms, ?1), execution_version = ?2, generation = ?3
                WHERE rowid = ?4", params![now_ms(), target.version, target.generation.to_string(), rowid])
        .map_err(|error| sqlite("写入任务领取状态", error))?;
    let mut snapshot = snapshot_by_rowid(&tx, rowid)?;
    tx.commit().map_err(|error| sqlite("提交任务领取", error))?;
    let cancellation = target
        .cooperative_actions
        .contains(&snapshot.action)
        .then(|| {
            snapshot.cancellation_requested = Some(false);
            Cancellation::new(snapshot.task_id.clone(), target.generation)
        });
    Ok(Some(Claimed {
        snapshot,
        target,
        input,
        cancellation,
    }))
}

fn finish_running(
    db: &Connection,
    task_id: &str,
    state: TaskState,
    output: Option<Vec<u8>>,
    error: Option<String>,
) -> StoreResult<()> {
    let state = match state {
        TaskState::Succeeded => "succeeded",
        TaskState::Failed => "failed",
        TaskState::OutcomeUnknown => "outcome_unknown",
        TaskState::Cancelled => "cancelled",
        _ => {
            return Err(err(
                TaskErrorCode::FailedPrecondition,
                "任务只可从运行中进入成功、失败、取消或结果未知",
            ));
        }
    };
    let changed = db.execute("UPDATE tasks SET state = ?1, updated_at_ms = MAX(updated_at_ms, ?2), output = ?3, error = ?4,
                                  generation = CASE WHEN ?1 = 'cancelled' THEN NULL ELSE generation END,
                                  execution_version = CASE WHEN ?1 = 'cancelled' THEN NULL ELSE execution_version END
                              WHERE task_id = ?5 AND state = 'running'",
        params![state, now_ms(), output, error, task_id]).map_err(|error| sqlite("持久化任务终态", error))?;
    if changed == 0 {
        get_owned(db, task_id, None)?;
        return Err(err(
            TaskErrorCode::FailedPrecondition,
            "只有运行中的任务可写入终态",
        ));
    }
    Ok(())
}

fn is_finish_state(state: &TaskState) -> bool {
    matches!(
        state,
        TaskState::Succeeded | TaskState::Failed | TaskState::OutcomeUnknown | TaskState::Cancelled
    )
}

fn snapshot_by_rowid(db: &Connection, rowid: i64) -> StoreResult<TaskSnapshot> {
    db.query_row(
        &format!("SELECT {SNAPSHOT_COLUMNS} FROM tasks WHERE rowid = ?1"),
        [rowid],
        read_snapshot,
    )
    .map_err(|error| sqlite("读取任务记录", error))
}

fn input_by_rowid(db: &Connection, rowid: i64) -> StoreResult<Vec<u8>> {
    db.query_row("SELECT input FROM tasks WHERE rowid = ?1", [rowid], |row| {
        row.get(0)
    })
    .map_err(|error| sqlite("读取任务输入", error))
}

fn read_snapshot(row: &Row<'_>) -> rusqlite::Result<TaskSnapshot> {
    let state = match row.get::<_, String>(4)?.as_str() {
        "queued" => TaskState::Queued,
        "running" => TaskState::Running,
        "succeeded" => TaskState::Succeeded,
        "failed" => TaskState::Failed,
        "outcome_unknown" => TaskState::OutcomeUnknown,
        "cancelled" => TaskState::Cancelled,
        _ => {
            return Err(conversion(
                4,
                rusqlite::types::Type::Text,
                "无法识别存储的任务状态",
            ));
        }
    };
    let generation = row
        .get::<_, Option<String>>(8)?
        .map(|value| value.parse::<u64>())
        .transpose()
        .map_err(|_| conversion(8, rusqlite::types::Type::Text, "存储的任务代次无效"))?;
    let output = row
        .get::<_, Option<Vec<u8>>>(9)?
        .as_deref()
        .map(serde_json::from_slice::<Object>)
        .transpose()
        .map_err(|_| {
            conversion(
                9,
                rusqlite::types::Type::Blob,
                "存储的任务输出不是有效的 JSON 对象",
            )
        })?;
    Ok(TaskSnapshot {
        task_id: row.get(0)?,
        plugin_id: row.get(1)?,
        action: row.get(2)?,
        request_id: row.get(3)?,
        state,
        created_at_ms: row.get(5)?,
        updated_at_ms: row.get(6)?,
        plugin_version: row.get(7)?,
        generation,
        output,
        error: row.get(10)?,
        cancellation_requested: None,
    })
}

fn conversion(index: usize, kind: rusqlite::types::Type, message: &str) -> rusqlite::Error {
    rusqlite::Error::FromSqlConversionFailure(
        index,
        kind,
        Box::new(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            message,
        )),
    )
}

fn encode_payload(value: &Object) -> StoreResult<Vec<u8>> {
    let bytes = serde_json::to_vec(value).map_err(|_| {
        err(
            TaskErrorCode::InvalidArgument,
            "任务载荷无法序列化为 JSON 对象",
        )
    })?;
    if bytes.len() > MAX_TASK_PAYLOAD {
        return Err(err(
            TaskErrorCode::ResourceExhausted,
            format!("任务载荷超过 {MAX_TASK_PAYLOAD} 字节上限"),
        ));
    }
    Ok(bytes)
}

fn decode_input(bytes: &[u8]) -> StoreResult<Object> {
    serde_json::from_slice(bytes).map_err(|_| {
        err(
            TaskErrorCode::Internal,
            "存储的任务输入不是有效的 JSON 对象",
        )
    })
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(i64::MAX as u128) as i64
}

fn sqlite(step: &str, error: rusqlite::Error) -> TaskError {
    err(TaskErrorCode::Internal, format!("{step}失败：{error}"))
}

fn err(code: TaskErrorCode, message: impl Into<String>) -> TaskError {
    TaskError {
        code,
        message: message.into(),
    }
}

fn input_conflict() -> TaskError {
    err(
        TaskErrorCode::Conflict,
        "同一插件、动作和请求号已关联不同输入",
    )
}

fn not_found() -> TaskError {
    err(TaskErrorCode::NotFound, "任务不存在")
}

fn stopped() -> TaskError {
    err(TaskErrorCode::Unavailable, "任务存储线程不可用或已关闭")
}
