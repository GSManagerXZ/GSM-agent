use crate::{
    model::{self, Instance, Lifecycle, LifecycleInput, Run, Save, State},
    platform,
    run_logs::{LogConfig, RunLogs},
    store::{self, Data, Operation},
    terminal::{self, Terminals},
    wire::{Answer, Command, Fault},
};
use anyhow::Result;
use gsm_plugin_sdk::resource::{RESOURCE_GET_ACTION, ResourceQuery};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
    sync::{Arc, Condvar, Mutex},
    time::{Duration, Instant},
};
use uuid::Uuid;

const STOP_LIMIT: Duration = Duration::from_secs(7);

struct Inner {
    data: Data,
    active: BTreeMap<Uuid, Arc<Mutex<platform::Process>>>,
    busy: BTreeSet<Uuid>,
    graceful: BTreeSet<Uuid>,
    forced: BTreeSet<Uuid>,
    retiring: bool,
}

pub struct Service {
    path: PathBuf,
    owner: Uuid,
    inner: Mutex<Inner>,
    changed: Condvar,
    logs: RunLogs,
    policy: Mutex<PathBuf>,
    terminals: Terminals,
    resources: platform::Resources,
    resource_environment: bool,
}

impl Service {
    pub fn open(path: &Path, owner: Uuid, delegated: bool) -> Result<Self> {
        let directory = store::directory(path);
        crate::activation::private_directory(&directory)?;
        let mut data = store::read_data(path)?;
        data.stale();
        let policy = directory.join("log-policy.json");
        // 先恢复配额再打开存储；拿不到有效快照时，不能按默认容量误删旧记录。
        let conservative = LogConfig {
            instance_log_limit_mib: 0,
            node_log_limit_mib: 0,
        };
        let config = match store::read_json::<LogConfig>(&policy) {
            Ok(Some(config)) if config.validate().is_ok() => config,
            Ok(None) => conservative,
            result => {
                eprintln!(
                    "WARN process-native 无法恢复有效日志配额，等待 Worker 重新确认：{result:?}"
                );
                conservative
            }
        };
        let logs = RunLogs::open(&directory.join("logs"), config)?;
        store::persist(path, &data)?;
        Ok(Self {
            path: path.to_path_buf(),
            owner,
            inner: Mutex::new(Inner {
                data,
                active: BTreeMap::new(),
                busy: BTreeSet::new(),
                graceful: BTreeSet::new(),
                forced: BTreeSet::new(),
                retiring: false,
            }),
            changed: Condvar::new(),
            logs,
            policy: Mutex::new(policy),
            terminals: Terminals::default(),
            resources: platform::Resources::new(path, delegated),
            resource_environment: delegated,
        })
    }

    pub fn resource_environment(&self) -> bool {
        self.resource_environment
    }

    pub fn dispatch(self: &Arc<Self>, command: Command, peer_resources: bool) -> Answer {
        match command {
            Command::Check | Command::Retire => {
                let mut inner = self.inner.lock().unwrap();
                if !inner.active.is_empty()
                    || !inner.busy.is_empty()
                    || inner.data.instances.values().any(|item| item.state.busy())
                {
                    return Err(Fault::unavailable(
                        "仍有活进程、在途操作或未知运行，不能退役",
                    ));
                }
                if matches!(command, Command::Retire) {
                    inner.retiring = true;
                }
                Ok(json!({}))
            }
            Command::LogConfig => {
                let _policy = self.policy.lock().unwrap();
                value(self.logs.config())
            }
            Command::FindOperation {
                task_id,
                fingerprint,
            } => self
                .inner
                .lock()
                .unwrap()
                .data
                .operations
                .get(&task_id)
                .filter(|entry| entry.fingerprint == fingerprint && entry.owner_id == self.owner)
                .map(result)
                .unwrap_or_else(|| Err(Fault::unknown("原任务键、参数摘要或所有者未能确认"))),
            Command::ApplyConfig { config } => {
                config
                    .validate()
                    .map_err(|error| Fault::invalid(error.to_string()))?;
                let policy = self.policy.lock().unwrap();
                store::atomic_json(&policy, &config).map_err(Fault::internal)?;
                value(self.logs.apply(config).map_err(Fault::internal)?)
            }
            Command::Terminal { operation } => self.terminals.dispatch(operation),
            Command::ResourceSample { query } if peer_resources => self.resource_sample(query),
            Command::ResourceSample { .. } => Err(Fault::unavailable("请求方未协商当前资源协议")),
            Command::Invoke {
                action,
                input,
                task_id,
            } => self.invoke(&action, input, task_id, peer_resources),
        }
    }

    fn invoke(
        self: &Arc<Self>,
        action: &str,
        input: Value,
        task_id: Option<String>,
        peer_resources: bool,
    ) -> Answer {
        match action {
            "instance.list" | "instance.get" | "instance.operation" => {
                read_action(&self.inner.lock().unwrap().data, action, input)
            }
            "instance.logs" => {
                let input: LogInput = parse(input)?;
                let data = self.inner.lock().unwrap();
                let runs = log_runs(&data.data, input.instance_id)?;
                let Some(run_id) = input.run_id else {
                    if input.after_seq.is_some() || input.limit.is_some() {
                        return Err(Fault::invalid("日志游标或上限需要 runId"));
                    }
                    return history(runs);
                };
                let run = runs
                    .iter()
                    .find(|run| run.run_id == run_id && run.mode == model::Mode::Native)
                    .ok_or_else(|| Fault::missing("没有该普通进程的日志运行代次"))?
                    .clone();
                drop(data);
                let after = input
                    .after_seq
                    .as_deref()
                    .map(str::parse::<u64>)
                    .transpose()
                    .map_err(|_| Fault::invalid("afterSeq 必须为十进制无符号整数字符串"))?
                    .unwrap_or(0);
                let limit = input.limit.unwrap_or(65_536.0);
                if limit.fract() != 0.0 || !(1.0..=262_144.0).contains(&limit) {
                    return Err(Fault::invalid("limit 必须是 1 到 262144 间的字节数"));
                }
                match self
                    .logs
                    .query(input.instance_id, run_id, after, limit as usize)
                    .map_err(Fault::internal)?
                {
                    Some(page) => value(page),
                    None => Ok(
                        json!({"enabled":run.record_logs,"exitedAtMs":run.exited_at_ms,"complete":!run.state.busy(),"highWaterSequence":null,"firstAvailableSequence":null,"lastAvailableSequence":null,"nextAfterSequence":after.to_string(),"gap":false,"hasMore":false,"unavailable":run.record_logs,"droppedChunks":"0","minimumNextBytes":null,"chunks":[]}),
                    ),
                }
            }
            RESOURCE_GET_ACTION if peer_resources => self.resource_sample(parse(input)?),
            RESOURCE_GET_ACTION => Err(Fault::unavailable("请求方未协商当前资源协议")),
            "instance.save" => self.save(parse(input)?, peer_resources),
            "instance.delete" => self.delete(parse::<InstanceInput>(input)?.instance_id),
            "instance.forceStop" if task_id.is_none() => self.force_stop(parse(input)?),
            "instance.purgeLocalData" if task_id.is_some() => {
                let id = parse::<InstanceInput>(input)?.instance_id;
                if id.is_nil() {
                    return Err(Fault::invalid("缺少有效实例 ID"));
                }
                let inner = self.inner.lock().unwrap();
                if inner.data.instances.contains_key(&id)
                    || inner.busy.contains(&id)
                    || inner.active.contains_key(&id)
                {
                    return Err(Fault::unavailable(
                        "须先删除已停止的原生实例定义，未清理实例日志",
                    ));
                }
                drop(inner);
                let logs = self
                    .logs
                    .purge_instance(id)
                    .map_err(|error| match error.kind() {
                        std::io::ErrorKind::WouldBlock => Fault::unavailable(error.to_string()),
                        _ => Fault::unknown(error.to_string()),
                    })?;
                Ok(json!({"instanceId":id,"logFilesRemoved":logs}))
            }
            "instance.start" | "instance.stop" | "instance.restart" | "instance.stopGracefully" => {
                let key = task_id
                    .filter(|key| !key.is_empty() && key.len() <= 128)
                    .ok_or_else(|| Fault::invalid("生命周期操作必须从宿主持久任务派发"))?;
                let operation = match action {
                    "instance.start" => Lifecycle::Start,
                    "instance.stop" => Lifecycle::Stop,
                    "instance.stopGracefully" => Lifecycle::StopGracefully,
                    _ => Lifecycle::Restart,
                };
                self.lifecycle(key, operation, parse(input)?)
            }
            _ => Err(Fault::missing("没有此实例动作")),
        }
    }

    fn resource_sample(&self, query: ResourceQuery) -> Answer {
        let (id, run_id) = crate::resource::target(&query)?;
        let process =
            {
                let inner = self.inner.lock().unwrap();
                let run = find(&inner.data, id)?
                    .run
                    .as_ref()
                    .filter(|run| run.run_id == run_id && run.state.busy())
                    .ok_or_else(|| Fault::missing("指定运行代次已结束或不存在"))?;
                if run.mode != model::Mode::Native {
                    return Err(Fault::unavailable("PTY 不提供普通进程资源统计"));
                }
                inner.active.get(&id).cloned().ok_or_else(|| {
                    Fault::unavailable("原生 Runner 没有该运行代次的已核验进程句柄")
                })?
            };
        // 只持有已锁定代次的进程对象；不按实例 ID 重查，不读取下一代次。
        let mut process = process.lock().map_err(Fault::internal)?;
        let sample = process
            .sample()
            .map_err(|error| Fault::unavailable(format!("资源统计不可用：{error:#}")))?
            .ok_or_else(|| Fault::missing("指定运行代次已结束"))?;
        value(sample)
    }

    fn commit(&self, inner: &mut Inner, update: impl FnOnce(&mut Data)) -> Result<(), Fault> {
        let mut next = inner.data.clone();
        update(&mut next);
        store::persist(&self.path, &next).map_err(Fault::internal)?;
        inner.data = next;
        Ok(())
    }

    fn save(&self, input: Save, peer_resources: bool) -> Answer {
        input.config.validate_dimensions().map_err(Fault::invalid)?;
        input.config.validate_limits().map_err(Fault::invalid)?;
        if input.config.stop_on_stdin_eof
            && (!cfg!(windows) || input.config.mode != model::Mode::Native)
        {
            return Err(Fault::invalid(
                "通过标准输入 EOF 停止仅适用于支持 EOF 的 Windows 普通进程",
            ));
        }
        if input.name.trim().is_empty()
            || input.config.program.trim().is_empty()
            || input.config.program.contains('\0')
            || input.config.args.iter().any(|arg| arg.contains('\0'))
            || input
                .config
                .cwd
                .as_ref()
                .is_some_and(|cwd| cwd.is_empty() || cwd.contains('\0'))
        {
            return Err(Fault::invalid("名称、程序、参数或工作目录格式无效"));
        }
        let mut inner = self.inner.lock().unwrap();
        writable(&inner)?;
        let mut instance = if let Some(id) = input.instance_id {
            find(&inner.data, id)?.clone()
        } else {
            Instance {
                instance_id: Uuid::new_v4(),
                name: String::new(),
                config: input.config.clone(),
                revision: 0,
                state: State::Stopped,
                run: None,
            }
        };
        if !peer_resources
            && (!input.config.limits.is_empty() || !instance.config.limits.is_empty())
        {
            return Err(Fault::unavailable(
                "请求方未协商当前资源协议，不能写入或清除已配置限额",
            ));
        }
        if !input.config.limits.is_empty() {
            self.resources
                .verify_limits(&input.config.limits)
                .map_err(limit_unavailable)?;
        }
        instance.name = input.name;
        instance.config = input.config;
        instance.revision = instance
            .revision
            .checked_add(1)
            .ok_or_else(|| Fault::internal("配置版本溢出"))?;
        self.commit(&mut inner, |data| {
            data.instances
                .insert(instance.instance_id, instance.clone());
        })?;
        value(instance)
    }

    fn delete(&self, id: Uuid) -> Answer {
        let mut inner = self.inner.lock().unwrap();
        writable(&inner)?;
        if find(&inner.data, id)?.state.busy() || inner.busy.contains(&id) {
            return Err(Fault::invalid("只允许删除已确认停止的实例"));
        }
        self.commit(&mut inner, |data| {
            data.instances.remove(&id);
            data.runs.remove(&id);
        })?;
        Ok(json!({"deleted":true,"instanceId":id}))
    }

    fn lifecycle(self: &Arc<Self>, key: String, kind: Lifecycle, input: LifecycleInput) -> Answer {
        let id = input.instance_id;
        let fingerprint = hex::encode(Sha256::digest(
            serde_json::to_vec(&(kind, &input)).map_err(Fault::internal)?,
        ));
        let config = {
            let mut inner = self.inner.lock().unwrap();
            if let Some(operation) = inner.data.operations.get(&key) {
                if operation.fingerprint != fingerprint {
                    return Err(Fault::invalid("原任务键已用于不同操作"));
                }
                return result(operation);
            }
            writable(&inner)?;
            if inner.busy.contains(&id) {
                return Err(Fault::unavailable("此实例已有在途生命周期操作"));
            }
            let instance = find(&inner.data, id)?;
            if let Some(text) = &input.stop_input
                && (kind != Lifecycle::StopGracefully
                    || text.is_empty()
                    || text.len() > 4096
                    || !instance
                        .run
                        .as_ref()
                        .is_some_and(|run| run.mode == model::Mode::Pty))
            {
                return Err(Fault::invalid(
                    "退出输入只适用于原生 PTY 的正常停止，须为 1 到 4096 字节",
                ));
            }
            match kind {
                Lifecycle::Start if input.run_id.is_some() => {
                    return Err(Fault::invalid("开始动作不接受 runId"));
                }
                Lifecycle::Start if instance.state.busy() => {
                    return Err(Fault::invalid("实例已有活动运行"));
                }
                Lifecycle::Stop | Lifecycle::Restart | Lifecycle::StopGracefully
                    if !instance
                        .run
                        .as_ref()
                        .is_some_and(|run| Some(run.run_id) == input.run_id) =>
                {
                    return Err(Fault::invalid("runId 与当前运行代次不符"));
                }
                _ => (),
            }
            if instance.state == State::Unknown
                && !(matches!(kind, Lifecycle::Stop | Lifecycle::StopGracefully)
                    && (inner.active.contains_key(&id)
                        || (kind == Lifecycle::StopGracefully
                            && instance.run.as_ref().is_some_and(|run| {
                                run.mode == model::Mode::Pty
                                    && self
                                        .terminals
                                        .session(&terminal::reference(id, run.run_id))
                                        .is_ok()
                            }))))
            {
                return Err(Fault::unknown(
                    "原运行状态未知且不能确认安全处置；仅持有原运行句柄时可再次显式停止",
                ));
            }
            let config = instance.config.clone();
            if !matches!(kind, Lifecycle::Stop | Lifecycle::StopGracefully) {
                config.validate_limits().map_err(Fault::invalid)?;
                if kind == Lifecycle::Restart && !config.limits.is_empty() {
                    // 限额不可用时保留原运行；实际新运行仍在 exec 前再次设置核验。
                    self.resources
                        .verify_limits(&config.limits)
                        .map_err(limit_unavailable)?;
                }
            }
            self.commit(&mut inner, |data| {
                data.operations.insert(
                    key.clone(),
                    Operation {
                        fingerprint,
                        owner_id: self.owner,
                        instance_id: id,
                        result: None,
                    },
                );
            })?;
            inner.busy.insert(id);
            config
        };
        let answer = (|| {
            if matches!(
                kind,
                Lifecycle::Stop | Lifecycle::Restart | Lifecycle::StopGracefully
            ) {
                self.stop(
                    id,
                    kind == Lifecycle::StopGracefully,
                    input.stop_input.as_deref(),
                )?;
            }
            if matches!(kind, Lifecycle::Start | Lifecycle::Restart) {
                self.start(id, config)?;
            }
            let inner = self.inner.lock().unwrap();
            let mut reply = value(find(&inner.data, id)?.clone())?;
            if kind == Lifecycle::StopGracefully {
                let forced = input.run_id.is_some_and(|run| inner.forced.contains(&run));
                reply["stopMode"] = json!(if forced { "forced" } else { "exited" });
            }
            Ok(reply)
        })();
        let mut inner = self.inner.lock().unwrap();
        let committed = self.commit(&mut inner, |data| {
            data.operations.get_mut(&key).unwrap().result = Some(answer.clone());
        });
        inner.busy.remove(&id);
        if let Some(run_id) = input.run_id {
            inner.graceful.remove(&run_id);
            inner.forced.remove(&run_id);
        }
        committed.map_err(|error| {
            Fault::unknown(format!("不能持久保存原操作结果：{}", error.message))
        })?;
        answer
    }

    fn start(self: &Arc<Self>, id: Uuid, config: model::Config) -> Result<(), Fault> {
        let mut run = Run::starting(&config);
        self.commit(&mut self.inner.lock().unwrap(), |data| {
            data.update_run(id, run.clone())
        })?;
        if config.mode == model::Mode::Pty {
            return self.start_pty(id, config, run);
        }
        let spawned = match platform::spawn(&config, &self.path, &self.resources, run.run_id) {
            Ok(spawned) => spawned,
            Err(error) => {
                let detail = format!("启动原生程序失败：{error:#}");
                run.state = State::Exited;
                run.exited_at_ms = Some(model::now_ms());
                run.error = Some(detail.clone());
                self.commit(&mut self.inner.lock().unwrap(), |data| {
                    data.update_run(id, run)
                })?;
                return Err(Fault::internal(detail));
            }
        };
        let capture = self.logs.begin(id, run.run_id, config.record_logs);
        let drain_result = capture.spawn_drains(spawned.stdout, spawned.stderr);
        let process = Arc::new(Mutex::new(spawned.process));
        run.state = State::Running;
        run.pid = Some(spawned.pid);
        run.started_at_ms = Some(model::now_ms());
        let mut inner = self.inner.lock().unwrap();
        let saved = self.commit(&mut inner, |data| data.update_run(id, run.clone()));
        if let Err(error) = &saved {
            run.error = Some(format!(
                "进程已启动，写入持久运行状态失败：{}",
                error.message
            ));
            inner.data.update_run(id, run.clone());
        }
        inner.active.insert(id, process.clone());
        let service = Arc::clone(self);
        let run_id = run.run_id;
        let link = process.clone();
        let watcher_capture = capture.clone();
        let watcher = std::thread::Builder::new()
            .name("native-process-watch".into())
            .spawn(move || service.watch(id, run_id, link, watcher_capture));
        if let Err(error) = watcher {
            process.lock().unwrap().request_stop();
            // 请求线程接管停止确认；不会把无监控进程当成已启动成功。
            drop(inner);
            self.watch(id, run_id, process, capture);
            return Err(Fault::internal(error));
        }
        drop(inner);
        if let Err(error) = drain_result {
            process.lock().unwrap().request_stop();
            return Err(Fault::unknown(format!(
                "进程已创建但日志排空线程不可用，已请求终止：{error}"
            )));
        }
        saved.map_err(|error| {
            Fault::unknown(format!(
                "进程已创建，但运行状态未确认持久化：{}",
                error.message
            ))
        })
    }

    fn start_pty(
        self: &Arc<Self>,
        id: Uuid,
        config: model::Config,
        mut run: Run,
    ) -> Result<(), Fault> {
        let run_id = run.run_id;
        let session = match self.terminals.start(
            id,
            run_id,
            run_id,
            &config,
            &self.path,
            config.cols.unwrap_or(terminal::DEFAULT_COLS),
            config.rows.unwrap_or(terminal::DEFAULT_ROWS),
        ) {
            Ok(session) => session,
            Err(error) => {
                let detail = format!("启动 PTY 程序失败：{error:#}");
                run.state = State::Exited;
                run.exited_at_ms = Some(model::now_ms());
                run.error = Some(detail.clone());
                self.commit(&mut self.inner.lock().unwrap(), |data| {
                    data.update_run(id, run)
                })?;
                return Err(Fault::internal(detail));
            }
        };
        let info = session.info();
        run.state = State::Running;
        run.terminal_capable = true;
        run.cols = Some(info.cols);
        run.rows = Some(info.rows);
        run.started_at_ms = Some(info.started_at_unix_ms);
        run.pid = session.pid();
        let saved = {
            let mut inner = self.inner.lock().unwrap();
            let status = self.commit(&mut inner, |data| data.update_run(id, run.clone()));
            if let Err(error) = &status {
                run.error = Some(format!("PTY 已启动，但运行状态保存失败：{}", error.message));
                inner.data.update_run(id, run);
            }
            status
        };
        let service = self.clone();
        let watched = session.clone();
        if let Err(error) = std::thread::Builder::new()
            .name("native-pty-watch".into())
            .spawn(move || service.watch_pty(id, &watched))
        {
            if session.stop().is_ok() {
                self.watch_pty(id, &session);
            }
            return Err(Fault::unknown(format!(
                "PTY 已启动但监控线程不可用：{error}"
            )));
        }
        saved.map_err(|error| {
            Fault::unknown(format!(
                "PTY 已启动，但运行状态未确认持久化：{}",
                error.message
            ))
        })
    }

    fn watch_pty(&self, id: Uuid, session: &gsm_pty_runtime::Session) {
        let info = loop {
            if !session.is_live() {
                break session.info();
            }
            std::thread::sleep(Duration::from_millis(40));
        };
        let mut inner = self.inner.lock().unwrap();
        let mut run = inner.data.instances[&id].run.clone().unwrap();
        debug_assert_eq!(run.run_id, info.run.run_id);
        run.state = terminal::state(info.state);
        run.terminal_capable = false;
        run.cols = Some(info.cols);
        run.rows = Some(info.rows);
        run.exited_at_ms = Some(model::now_ms());
        if let Some(exit) = info.exit {
            run.exit_code = exit.code.map(i64::from);
            run.signal_name = exit.signal;
        }
        if let Some(error) = session.wait_error() {
            run.state = State::Unknown;
            run.exited_at_ms = None;
            run.error = Some(format!("无法确认 PTY 退出：{error}"));
        } else {
            run.error = session
                .output_drain_unavailable()
                .then(|| "PTY 尾部输出无法确认完整".into());
        }
        self.monitor_update(&mut inner, id, run);
        self.changed.notify_all();
    }

    fn force_stop(&self, input: LifecycleInput) -> Answer {
        if input.stop_input.is_some() {
            return Err(Fault::invalid("立即终止不接受退出输入"));
        }
        let id = input.instance_id;
        let run_id = input
            .run_id
            .filter(|id| !id.is_nil())
            .ok_or_else(|| Fault::invalid("立即终止需要非空 runId"))?;
        let mut inner = self.inner.lock().unwrap();
        let run = find(&inner.data, id)?
            .run
            .as_ref()
            .filter(|run| {
                run.run_id == run_id
                    && run.state == State::Stopping
                    && inner.graceful.contains(&run_id)
            })
            .ok_or_else(|| Fault::missing("指定运行代次没有正在等待的正常停止任务"))?;
        if inner.forced.contains(&run_id) {
            return Err(Fault::unavailable(
                "已受理该运行代次的立即终止，请查询原停止任务",
            ));
        }
        let accepted = match run.mode {
            model::Mode::Native => inner
                .active
                .get(&id)
                .ok_or_else(|| Fault::unknown("Runner 缺少原运行句柄，未发送立即终止"))?
                .lock()
                .unwrap()
                .force_stop(),
            model::Mode::Pty => self
                .terminals
                .session(&terminal::reference(id, run_id))?
                .force_stop()
                .map_err(|e| Fault::unknown(format!("未确认原 PTY 立即终止：{e:#}")))?,
        };
        if !accepted {
            return Err(Fault::missing("原运行已经退出，未发送立即终止"));
        }
        inner.forced.insert(run_id);
        Ok(json!({"accepted":true}))
    }

    fn stop(&self, id: Uuid, graceful: bool, stop_input: Option<&str>) -> Result<(), Fault> {
        let deadline = Instant::now() + STOP_LIMIT;
        let mut inner = self.inner.lock().unwrap();
        let mut run = find(&inner.data, id)?.run.clone().expect("已校验运行");
        if !run.state.busy() {
            return Ok(());
        }
        let process = if run.mode == model::Mode::Native {
            Some(
                inner
                    .active
                    .get(&id)
                    .cloned()
                    .ok_or_else(|| Fault::unknown("Runner 缺少已核验的进程句柄"))?,
            )
        } else {
            None
        };
        let session = if run.mode == model::Mode::Pty {
            match self.terminals.session(&terminal::reference(id, run.run_id)) {
                Ok(session) => Some(session),
                Err(error) if matches!(error.code, gsm_plugin_sdk::CallCode::NotFound) => None,
                Err(error) => return Err(error),
            }
        } else {
            None
        };
        // 会话缓存可能先淘汰已退出的 PTY；没有句柄时只等监控确认，不发出停止信号。
        if (process.is_some() || session.is_some()) && run.state != State::Stopping {
            run.state = State::Stopping;
            self.commit(&mut inner, |data| data.update_run(id, run.clone()))?;
        }
        let mut not_notified = false;
        if graceful && (process.is_some() || session.is_some()) {
            inner.graceful.insert(run.run_id);
            let notification = match (process, session) {
                (Some(process), _) => process.lock().unwrap().begin_graceful_stop(),
                (_, Some(session)) => session.begin_graceful_stop(stop_input.map(str::as_bytes)),
                _ => unreachable!(),
            };
            run.error = match notification {
                Ok(true) => None,
                Ok(false) => {
                    not_notified = true;
                    Some("此运行没有可用的正常退出通知；可等待程序退出或明确立即终止".into())
                }
                Err(error) => Some(format!("未确认已向原程序发出正常退出通知：{error:#}")),
            };
            if run.error.is_some() {
                self.monitor_update(&mut inner, id, run.clone());
            }
        } else {
            if let Some(process) = process {
                process.lock().unwrap().request_stop();
            }
            if let Some(session) = session {
                drop(inner);
                session
                    .stop()
                    .map_err(|error| Fault::unknown(format!("未确认 PTY 停止：{error:#}")))?;
                inner = self.inner.lock().unwrap();
            }
        }
        loop {
            let state = find(&inner.data, id)?
                .run
                .as_ref()
                .filter(|current| current.run_id == run.run_id)
                .ok_or_else(|| Fault::unknown("原运行代次已变化，无法核实停止结果"))?
                .state;
            match state {
                State::Stopped | State::Exited => return Ok(()),
                State::Unknown => {
                    return Err(Fault::unknown("无法核实进程树状态；请查询原运行代次"));
                }
                _ => (),
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                if graceful {
                    let no_signal = not_notified && !inner.forced.contains(&run.run_id);
                    let message = if no_signal {
                        "未执行正常退出通知，也未发送立即终止；原运行仍未退出"
                    } else {
                        "未在任务时限内确认原运行退出；请查询原运行代次"
                    };
                    let mut current = find(&inner.data, id)?.run.clone().expect("已核对运行");
                    current.state = if no_signal {
                        State::Running
                    } else {
                        State::Unknown
                    };
                    current.error = Some(message.into());
                    self.monitor_update(&mut inner, id, current);
                    return Err(if no_signal {
                        Fault::unavailable(message)
                    } else {
                        Fault::unknown(message)
                    });
                }
                return Err(Fault::unknown(
                    "未在任务时限内确认进程树退出；请查询原运行代次",
                ));
            }
            inner = self.changed.wait_timeout(inner, remaining).unwrap().0;
        }
    }

    fn watch(
        &self,
        id: Uuid,
        run_id: Uuid,
        process: Arc<Mutex<platform::Process>>,
        capture: crate::run_logs::RunCapture,
    ) {
        let mut last_error = None;
        let (exit, exited_at) = loop {
            let state = process.lock().unwrap().poll();
            match state {
                Ok(Some(exit)) => break (exit, model::now_ms()),
                Ok(None) if last_error.take().is_some() => {
                    let mut inner = self.inner.lock().unwrap();
                    let mut run = inner.data.instances[&id].run.clone().unwrap();
                    if run.state == State::Unknown {
                        run.state = if process.lock().unwrap().stopping() {
                            State::Stopping
                        } else {
                            State::Running
                        };
                        run.error = None;
                        self.monitor_update(&mut inner, id, run);
                        self.changed.notify_all();
                    }
                }
                Ok(None) => (),
                Err(error) => {
                    let error = format!("核验进程树失败：{error:#}");
                    if last_error.as_ref() != Some(&error) {
                        let mut inner = self.inner.lock().unwrap();
                        let mut run = inner.data.instances[&id].run.clone().unwrap();
                        run.state = State::Unknown;
                        run.error = Some(error.clone());
                        self.monitor_update(&mut inner, id, run);
                        self.changed.notify_all();
                    }
                    last_error = Some(error);
                }
            }
            std::thread::sleep(Duration::from_millis(40));
        };
        let drain_deadline = Instant::now() + Duration::from_secs(2);
        while !capture.drains_done() && Instant::now() < drain_deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        capture.finish(exited_at);
        let mut inner = self.inner.lock().unwrap();
        let mut run = inner.data.instances[&id].run.clone().unwrap();
        debug_assert_eq!(run.run_id, run_id);
        // 即使监控中曾暂时不可用，也以真实退出码和最新停止意图为准。
        run.state = if run.state == State::Stopping || process.lock().unwrap().stopping() {
            State::Stopped
        } else {
            State::Exited
        };
        run.exited_at_ms = Some(exited_at);
        run.exit_code = exit.code;
        run.signal = exit.signal;
        run.error = None;
        self.monitor_update(&mut inner, id, run);
        inner.active.remove(&id);
        self.changed.notify_all();
    }

    fn monitor_update(&self, inner: &mut Inner, id: Uuid, mut run: Run) {
        if let Err(error) = self.commit(inner, |data| data.update_run(id, run.clone())) {
            run.error = Some(format!("实际状态已核实，但持久化失败：{}", error.message));
            inner.data.update_run(id, run);
        }
    }
}

fn limit_unavailable(error: anyhow::Error) -> Fault {
    Fault::unavailable(format!("无法应用限额：{error:#}"))
}

fn writable(inner: &Inner) -> Result<(), Fault> {
    if inner.retiring {
        return Err(Fault::unavailable("Runner 正在退役"));
    }
    Ok(())
}
fn find(data: &Data, id: Uuid) -> Result<&Instance, Fault> {
    data.instances
        .get(&id)
        .ok_or_else(|| Fault::missing("实例不存在"))
}
fn result(operation: &Operation) -> Answer {
    operation
        .result
        .clone()
        .unwrap_or_else(|| Err(Fault::unknown("原操作尚无确定回执，不会再次派发")))
}
fn log_runs(data: &Data, id: Uuid) -> Result<&[Run], Fault> {
    find(data, id)?;
    Ok(data.runs.get(&id).map_or(&[], Vec::as_slice))
}
fn history(runs: &[Run]) -> Answer {
    Ok(
        json!({"runs": runs.iter().rev().filter(|run| run.mode == model::Mode::Native).take(128).collect::<Vec<_>>() }),
    )
}

pub fn read_action(data: &Data, action: &str, input: Value) -> Answer {
    match action {
        "instance.list" => {
            if !input.as_object().is_some_and(serde_json::Map::is_empty) {
                return Err(Fault::invalid("列表动作不接受参数"));
            }
            Ok(json!({"instances":data.instances.values().collect::<Vec<_>>() }))
        }
        "instance.get" => value(find(data, parse::<InstanceInput>(input)?.instance_id)?),
        "instance.operation" => {
            let key = parse::<OperationInput>(input)?.task_id;
            let operation = data.operations.get(&key).ok_or_else(|| {
                Fault::missing("Runner 没有原任务的持久操作记录；不能据此判断从未执行")
            })?;
            result(operation)
        }
        "instance.logs" => {
            let input: LogInput = parse(input)?;
            if input.run_id.is_some() {
                return Err(Fault::unavailable("原 Runner 不可达，不能确认日志页"));
            }
            history(log_runs(data, input.instance_id)?)
        }
        _ => Err(Fault::unavailable("原 Runner 不可达")),
    }
}

pub fn fallback(path: &Path, action: &str, input: Value) -> Answer {
    let mut data = store::read_data(path).map_err(Fault::internal)?;
    data.stale();
    read_action(&data, action, input)
}

fn value(input: impl serde::Serialize) -> Answer {
    serde_json::to_value(input).map_err(Fault::internal)
}
fn parse<T: serde::de::DeserializeOwned>(input: Value) -> Result<T, Fault> {
    serde_json::from_value(input).map_err(|err| Fault::invalid(format!("参数错误：{err}")))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct InstanceInput {
    instance_id: Uuid,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct OperationInput {
    task_id: String,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct LogInput {
    instance_id: Uuid,
    run_id: Option<Uuid>,
    after_seq: Option<String>,
    limit: Option<f64>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use gsm_plugin_sdk::CallCode;

    fn sample(service: &Service) -> (Uuid, model::Config) {
        let config = model::Config {
            mode: model::Mode::Native,
            program: "sample".into(),
            args: vec!["a & b".into()],
            cwd: None,
            record_logs: false,
            limits: Default::default(),
            cols: None,
            rows: None,
            stop_on_stdin_eof: false,
        };
        let saved = service
            .save(
                Save {
                    instance_id: None,
                    name: "test".into(),
                    config: config.clone(),
                },
                true,
            )
            .unwrap();
        (
            Uuid::parse_str(saved["instanceId"].as_str().unwrap()).unwrap(),
            config,
        )
    }

    #[test]
    fn legacy_worker_cannot_clear_limits_and_wrong_generation_cannot_sample() {
        let root = tempfile::tempdir().unwrap();
        let service = Arc::new(Service::open(root.path(), Uuid::new_v4(), false).unwrap());
        let (id, config) = sample(&service);
        let run = Run::starting(&config);
        service
            .commit(&mut service.inner.lock().unwrap(), |data| {
                data.update_run(id, run.clone());
                data.instances
                    .get_mut(&id)
                    .unwrap()
                    .config
                    .limits
                    .task_limit = Some(2);
            })
            .unwrap();
        assert!(matches!(
            service
                .save(
                    Save {
                        instance_id: Some(id),
                        name: "legacy".into(),
                        config: config.clone()
                    },
                    false
                )
                .unwrap_err()
                .code,
            CallCode::Unavailable
        ));
        let query = |run_id: Uuid| ResourceQuery {
            instance_id: id.to_string(),
            run_id: run_id.to_string(),
        };
        assert!(matches!(
            service
                .resource_sample(query(Uuid::new_v4()))
                .unwrap_err()
                .code,
            CallCode::NotFound
        ));
        assert!(matches!(
            service.resource_sample(query(run.run_id)).unwrap_err().code,
            CallCode::Unavailable
        ));
        let durable = store::read_data(root.path()).unwrap();
        assert_eq!(durable.instances[&id].config.limits.task_limit, Some(2));
        assert_eq!(durable.instances[&id].name, "test");
    }

    #[test]
    fn wrong_generation_does_not_change_persistent_run_or_record_a_signal() {
        let root = tempfile::tempdir().unwrap();
        let service = Arc::new(Service::open(root.path(), Uuid::new_v4(), false).unwrap());
        let (id, config) = sample(&service);
        let mut run = Run::starting(&config);
        run.state = State::Exited;
        run.exit_code = Some(37);
        service
            .commit(&mut service.inner.lock().unwrap(), |data| {
                data.update_run(id, run.clone())
            })
            .unwrap();
        let wrong = service
            .lifecycle(
                "wrong".into(),
                Lifecycle::Stop,
                LifecycleInput {
                    instance_id: id,
                    run_id: Some(Uuid::new_v4()),
                    stop_input: None,
                },
            )
            .unwrap_err();
        assert!(matches!(wrong.code, CallCode::InvalidArgument));
        let target = LifecycleInput {
            instance_id: id,
            run_id: Some(run.run_id),
            stop_input: None,
        };
        let receipt = service
            .lifecycle("same-key".into(), Lifecycle::Stop, target.clone())
            .unwrap();
        assert_eq!(receipt["run"]["exitCode"], 37);
        assert_eq!(
            service
                .lifecycle("same-key".into(), Lifecycle::Stop, target.clone())
                .unwrap(),
            receipt
        );
        let conflict = service
            .lifecycle("same-key".into(), Lifecycle::Restart, target)
            .unwrap_err();
        assert!(matches!(conflict.code, CallCode::InvalidArgument));
        let persisted = store::read_data(root.path()).unwrap();
        assert_eq!(
            read_action(
                &persisted,
                "instance.operation",
                json!({"taskId":"same-key"})
            )
            .unwrap(),
            receipt
        );
        assert!(!persisted.operations.contains_key("wrong"));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn immediately_terminates_only_the_waiting_run_while_normal_stop_is_pending() {
        let root = tempfile::tempdir().unwrap();
        let service = Arc::new(Service::open(root.path(), Uuid::new_v4(), false).unwrap());
        let (id, mut config) = sample(&service);
        config.program = "/bin/sh".into();
        config.args = vec![
            "-c".into(),
            "trap '' TERM; touch ready; i=0; while [ \"$i\" -lt 10 ]; do sleep 1; i=$((i+1)); done"
                .into(),
        ];
        config.cwd = Some(root.path().to_str().unwrap().into());
        service
            .save(
                Save {
                    instance_id: Some(id),
                    name: "stop probe".into(),
                    config,
                },
                true,
            )
            .unwrap();
        let started = service
            .lifecycle(
                "start-probe".into(),
                Lifecycle::Start,
                LifecycleInput {
                    instance_id: id,
                    run_id: None,
                    stop_input: None,
                },
            )
            .unwrap();
        let run = started["run"]["runId"].as_str().unwrap().parse().unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        while !root.path().join("ready").is_file() {
            assert!(Instant::now() < deadline, "原进程测试探针未就绪");
            std::thread::sleep(Duration::from_millis(10));
        }
        let target = |run_id| LifecycleInput {
            instance_id: id,
            run_id: Some(run_id),
            stop_input: None,
        };
        assert!(service.force_stop(target(run)).is_err());
        std::thread::scope(|scope| {
            let stop = scope.spawn(|| {
                service.lifecycle(
                    "normal-stop-probe".into(),
                    Lifecycle::StopGracefully,
                    target(run),
                )
            });
            let until = Instant::now() + Duration::from_secs(3);
            while !service.inner.lock().unwrap().graceful.contains(&run) {
                assert!(
                    Instant::now() < until && !stop.is_finished(),
                    "未进入正常停止等待"
                );
                std::thread::sleep(Duration::from_millis(10));
            }
            assert!(service.force_stop(target(Uuid::new_v4())).is_err());
            assert!(!stop.is_finished());
            assert_eq!(service.force_stop(target(run)).unwrap()["accepted"], true);
            let result = stop.join().unwrap().unwrap();
            assert_eq!(result["run"]["runId"], run.to_string());
            assert_eq!(result["run"]["signal"], libc::SIGKILL);
            assert!(service.force_stop(target(run)).is_err());
        });
    }

    #[test]
    fn offline_fallback_keeps_run_identity_but_does_not_report_it_running() {
        let root = tempfile::tempdir().unwrap();
        let service = Service::open(root.path(), Uuid::new_v4(), false).unwrap();
        let (id, config) = sample(&service);
        let mut run = Run::starting(&config);
        run.state = State::Running;
        service
            .commit(&mut service.inner.lock().unwrap(), |data| {
                data.update_run(id, run.clone())
            })
            .unwrap();
        let read = fallback(root.path(), "instance.get", json!({"instanceId":id})).unwrap();
        assert_eq!(read["state"], "unknown");
        assert_eq!(read["run"]["runId"], run.run_id.to_string());
        assert_eq!(
            store::read_data(root.path()).unwrap().instances[&id].state,
            State::Running
        );
    }
}
