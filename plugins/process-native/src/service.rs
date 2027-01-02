mod save_resolution;
mod stdin;
mod steam;
#[cfg(target_os = "linux")]
mod container;

pub(crate) use save_resolution::ResolveSave;

use crate::{
    events::{
        AUTO_START_EVENT, CRASH_RESTART_EVENT, CrashDecision, EventRecord, evaluate_crash,
        signal_label,
    },
    model::{self, Instance, Lifecycle, LifecycleInput, Run, Save, State},
    platform,
    run_logs::{LogConfig, RunLogs},
    store::{self, Data, Operation, SaveRecord},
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

pub(crate) mod jdk;

struct Inner {
    data: Data,
    launching_jdks: BTreeMap<Uuid, Uuid>,
    active: BTreeMap<Uuid, Arc<Mutex<platform::Process>>>,
    running_directories: BTreeMap<Uuid, gsm_steam_maintenance::Scope>,
    busy: BTreeSet<Uuid>,
    graceful: BTreeSet<Uuid>,
    forced: BTreeSet<Uuid>,
    retiring: bool,
    // 每个实例的延迟调度代次；使待执行的延迟崩溃重启或自启动作废的变更都会递增它。
    schedule_epochs: BTreeMap<Uuid, u64>,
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
        let host_boot = crate::events::current_host_boot_id();
        jdk::Usage::recover(&mut data, path, host_boot.as_deref());
        data.stale_with_host_boot(host_boot.as_deref());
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
                launching_jdks: BTreeMap::new(),
                active: BTreeMap::new(),
                running_directories: BTreeMap::new(),
                busy: BTreeSet::new(),
                graceful: BTreeSet::new(),
                forced: BTreeSet::new(),
                retiring: false,
                schedule_epochs: BTreeMap::new(),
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
            Command::WriteStdin { .. } => Err(Fault::invalid("受管输入需要专用 Runner 调用")),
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
            Command::AgentBoot { boot_id } => self.handle_agent_boot(&boot_id),
            Command::JdkGuard { environment_id } => self.jdk_guard(environment_id),
            Command::Edit { request_id, input } => {
                if request_id.is_empty()
                    || !input.get("instanceId").is_some_and(Value::is_string)
                    || input.get("createId").is_some()
                {
                    return Err(Fault::invalid(
                        "带编号编辑须指定原实例和请求号，不能创建实例",
                    ));
                }
                self.save_with_request(parse(input)?, peer_resources, Some(&request_id))
            }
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
            "steam.maintenance.check" if task_id.is_none() => self.steam_check(parse(input)?),
            "instance.list" | "instance.get" | "instance.operation" => {
                read_action(&self.inner.lock().unwrap().data, action, input)
            }
            "instance.environmentCheck" => {
                let id = parse::<InstanceInput>(input)?.instance_id;
                let instance = find(&self.inner.lock().unwrap().data, id)?.clone();
                instance.config.java(&self.path).map_err(|e| {
                    Fault::unavailable(format!("JDK 预检失败：{e:#}，未停止原运行"))
                })?;
                Ok(
                    json!({"instanceId":id,"revision":instance.revision,"environmentId":instance.config.environment_id,"ready":true}),
                )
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
            "instance.events.get" => {
                let id = parse::<InstanceInput>(input)?.instance_id;
                let inner = self.inner.lock().unwrap();
                let instance = find(&inner.data, id)?;
                Ok(json!({
                    "instanceId": instance.instance_id,
                    "events": instance.events,
                    "eventState": instance.event_state,
                }))
            }
            "instance.events.save" => self.save_events(parse(input)?),
            "instance.resolveSave" if task_id.is_none() => {
                self.resolve_save(ResolveSave::parse(input)?)
            }
            "instance.save" => {
                if input
                    .get("createId")
                    .is_some_and(|id| !id.is_string() || input.get("instanceId").is_some())
                {
                    return Err(Fault::invalid(
                        "createId 必须为 UUID 字符串且不能与 instanceId 同时提交",
                    ));
                }
                self.save(parse(input)?, peer_resources)
            }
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
            "instance.start"
            | "instance.stop"
            | "instance.restart"
            | "instance.stopGracefully"
            | "instance.kill" => {
                let key = task_key(task_id)?;
                let operation = match action {
                    "instance.start" => Lifecycle::Start,
                    "instance.stop" => Lifecycle::Stop,
                    "instance.stopGracefully" => Lifecycle::StopGracefully,
                    "instance.kill" => Lifecycle::Kill,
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
        self.save_with_request(input, peer_resources, None)
    }

    fn save_with_request(
        &self,
        mut input: Save,
        peer_resources: bool,
        request_id: Option<&str>,
    ) -> Answer {
        input.config.validate_dimensions().map_err(Fault::invalid)?;
        if input.config.managed_stdin == Some(true) && input.config.mode != model::Mode::Native {
            return Err(Fault::invalid(
                "受管 stdin 只适用于普通原生进程，PTY 继续使用终端",
            ));
        }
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
        let edit_id = request_id.and_then(|key| Uuid::parse_str(key).ok());
        if let Some(id) = input.instance_id {
            if let Some(record) = edit_id.and_then(|key| inner.data.save_requests.get(&key)) {
                return Err(Fault::invalid(match record {
                    SaveRecord::Sealed { .. } => "原保存请求已封存，未修改实例；请使用新请求号编辑",
                    SaveRecord::Applied => "原保存请求已执行，未重复保存；请核对现有配置",
                }));
            }
            // 旧 Worker 不带原请求号，无法排除是已经封存的迟到保存。
            if request_id.is_none()
                && inner.data.save_requests.values().any(|record| {
                    matches!(record, SaveRecord::Sealed { instance_id, .. } if *instance_id == id)
                })
            {
                return Err(Fault::unavailable(
                    "此实例已有封存记录，不能接受无编号编辑；请更新原生插件后使用新请求号",
                ));
            }
        }
        if let Some(id) = input.create_id {
            if id.is_nil() {
                return Err(Fault::invalid("createId 不能是全零 UUID"));
            }
            if inner.data.instances.contains_key(&id) {
                return Err(Fault::invalid(
                    "createId 对应的实例已存在，未修改定义；请查询原实例",
                ));
            }
        }
        let mut instance = if let Some(id) = input.instance_id {
            let current = find(&inner.data, id)?;
            if current.instance_id != id {
                return Err(Fault::invalid("实例定义与索引身份不符，未保存；请核对存储"));
            }
            current.clone()
        } else {
            Instance {
                instance_id: input.create_id.unwrap_or_else(Uuid::new_v4),
                name: String::new(),
                config: input.config.clone(),
                revision: 0,
                state: State::Stopped,
                run: None,
                events: Default::default(),
                event_state: Default::default(),
                manual_stop_run_id: None,
            }
        };
        input.config.environment_id = input
            .config
            .environment_id
            .or(instance.config.environment_id)
            .filter(Option::is_some);
        if input.instance_id.is_none()
            || input.config.environment_id != instance.config.environment_id
        {
            input
                .config
                .java(&self.path)
                .map_err(|e| Fault::unavailable(format!("无法绑定 JDK：{e:#}，未保存实例")))?;
        }
        input.config.cpu_cores = input
            .config
            .cpu_cores
            .or_else(|| instance.config.cpu_cores.clone())
            .filter(|cores| !cores.is_empty());
        verify_resources(&input.config)?;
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
        let _maintenance = self.steam_allowed(
            input.instance_id.or(input.create_id),
            [&instance.config, &input.config],
        )?;
        let managed_stdin = input.config.managed_stdin.or(instance.config.managed_stdin);
        instance.name = input.name;
        instance.config = input.config;
        instance.config.managed_stdin = managed_stdin.filter(|enabled| *enabled);
        if instance.config.mode == model::Mode::Pty && instance.config.managed_stdin.is_some() {
            return Err(Fault::invalid("改为 PTY 前请明确关闭受管 stdin"));
        }
        instance.revision = instance
            .revision
            .checked_add(1)
            .ok_or_else(|| Fault::internal("配置版本溢出"))?;
        self.commit(&mut inner, |data| {
            if let Some(key) = edit_id {
                data.save_requests.insert(key, SaveRecord::Applied);
            }
            data.instances
                .insert(instance.instance_id, instance.clone());
        })?;
        value(instance)
    }

    fn delete(&self, id: Uuid) -> Answer {
        let mut inner = self.inner.lock().unwrap();
        writable(&inner)?;
        let instance = find(&inner.data, id)?;
        if instance.state.busy() || inner.busy.contains(&id) {
            return Err(Fault::invalid("只允许删除已确认停止的实例"));
        }
        let _maintenance = self.steam_allowed(Some(id), [&instance.config])?;
        self.commit(&mut inner, |data| {
            data.instances.remove(&id);
            data.runs.remove(&id);
        })?;
        inner.running_directories.remove(&id);
        Ok(json!({"deleted":true,"instanceId":id}))
    }

    fn lifecycle(self: &Arc<Self>, key: String, kind: Lifecycle, input: LifecycleInput) -> Answer {
        let id = input.instance_id;
        let fingerprint = fingerprint(&(kind, &input))?;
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
            let _maintenance = self.steam_allowed(Some(id), [&instance.config])?;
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
                Lifecycle::Kill => {
                    let run_id = input
                        .run_id
                        .filter(|id| !id.is_nil())
                        .ok_or_else(|| Fault::invalid("直接终止需要非空 runId"))?;
                    let run = instance
                        .run
                        .as_ref()
                        .filter(|run| run.run_id == run_id && run.state == State::Running)
                        .ok_or_else(|| {
                            Fault::missing("原代次不在运行；正常停机等待请使用其原任务及立即终止")
                        })?;
                    if match run.mode {
                        model::Mode::Native => !inner.active.contains_key(&id),
                        model::Mode::Pty => !self
                            .terminals
                            .session(&terminal::reference(id, run_id))?
                            .is_live(),
                    } {
                        return Err(Fault::missing("没有原代次活动句柄，未发送终止"));
                    }
                }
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
            if matches!(kind, Lifecycle::Start | Lifecycle::Restart) {
                self.check_storage(id, &config)?;
                verify_resources(&config)?;
                if kind == Lifecycle::Restart {
                    config.java(&self.path).map_err(|e| {
                        Fault::unavailable(format!("重启前核对 JDK 失败：{e:#}，已保留原运行"))
                    })?;
                }
                if kind == Lifecycle::Restart && !config.limits.is_empty() {
                    // 限额不可用时保留原运行；实际新运行仍在 exec 前再次设置核验。
                    self.resources
                        .verify_limits(&config.limits)
                        .map_err(limit_unavailable)?;
                }
            }
            let starts = kind == Lifecycle::Start;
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
                let instance = data.instances.get_mut(&id).expect("已校验实例");
                // 手动操作使尚未执行的延迟崩溃重启作废。
                instance.event_state.pending_restart_at_ms = None;
                if starts {
                    // 手动启动开启新一轮运行：清除停止抑制，并复位熔断与累计次数。
                    instance.manual_stop_run_id = None;
                    instance.event_state.crash_retries = 0;
                    instance.event_state.circuit_open = false;
                    instance.event_state.circuit_reason = None;
                } else if let Some(run_id) = input.run_id {
                    // 显式停止（含重启的停止阶段）优先于该代次的延迟崩溃重启。
                    instance.manual_stop_run_id = Some(run_id);
                }
            })?;
            bump_schedule(&mut inner, id);
            inner.busy.insert(id);
            if matches!(kind, Lifecycle::Start | Lifecycle::Restart)
                && let Some(jdk) = config.environment_id.flatten()
            {
                inner.launching_jdks.insert(id, jdk);
            }
            config
        };
        let answer = (|| {
            if matches!(
                kind,
                Lifecycle::Stop | Lifecycle::Restart | Lifecycle::StopGracefully | Lifecycle::Kill
            ) {
                self.stop(id, kind, input.stop_input.as_deref())?;
            }
            if matches!(kind, Lifecycle::Start | Lifecycle::Restart) {
                self.start(id, config)?;
            }
            let inner = self.inner.lock().unwrap();
            let mut reply = value(find(&inner.data, id)?.clone())?;
            if matches!(kind, Lifecycle::StopGracefully | Lifecycle::Kill) {
                let forced = kind == Lifecycle::Kill
                    || input.run_id.is_some_and(|run| inner.forced.contains(&run));
                reply["stopMode"] = json!(if forced { "forced" } else { "exited" });
            }
            Ok(reply)
        })();
        let mut inner = self.inner.lock().unwrap();
        let committed = self.commit(&mut inner, |data| {
            data.operations.get_mut(&key).unwrap().result = Some(answer.clone());
        });
        inner.busy.remove(&id);
        inner.launching_jdks.remove(&id);
        if let Some(run_id) = input.run_id {
            inner.graceful.remove(&run_id);
            inner.forced.remove(&run_id);
        }
        // 等待在途操作结束的退出监控据此继续判定崩溃重启。
        self.changed.notify_all();
        committed.map_err(|error| {
            Fault::unknown(format!("不能持久保存原操作结果：{}", error.message))
        })?;
        answer
    }

    fn check_storage(&self, id: Uuid, config: &model::Config) -> Result<(), Fault> {
        crate::storage_gate::check(&self.path, id, config.cwd.as_deref().into_iter())
            .map_err(|e| Fault::unavailable(format!("未启动：磁盘配额核对失败：{e:#}")))
    }

    fn start(self: &Arc<Self>, id: Uuid, config: model::Config) -> Result<(), Fault> {
        self.check_storage(id, &config)?;
        // 监督器直接调用此处，不能只在手动生命周期入口核对当前 CPU 集合。
        verify_resources(&config)?;
        let mut run = Run::starting(&config);
        {
            let mut inner = self.inner.lock().unwrap();
            let _maintenance = self.steam_allowed(Some(id), [&config])?;
            config.java(&self.path).map_err(|_| Fault::unavailable("无法核实已绑定 JDK，未启动"))?;
            self.commit(&mut inner, |data| {
                data.jdk_usage.get_or_insert_default().runs.insert(run.run_id, config.environment_id.flatten());
                data.update_run(id, run.clone());
            })?;
            steam::remember_running_directory(&mut inner, id, &config);
        }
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
        run.managed_stdin = config.managed_stdin == Some(true);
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
            self.wait_exit(id, run_id, &process, capture);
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
                self.wait_pty_exit(id, &session);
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

    fn watch_pty(self: &Arc<Self>, id: Uuid, session: &gsm_pty_runtime::Session) {
        let run = self.wait_pty_exit(id, session);
        self.maybe_schedule_crash_restart(id, run);
    }

    fn wait_pty_exit(&self, id: Uuid, session: &gsm_pty_runtime::Session) -> Run {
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
        let contained_exit = cfg!(windows) && run.state != State::Unknown;
        self.monitor_exit(&mut inner, id, run.clone(), contained_exit);
        self.changed.notify_all();
        run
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
        // 立即终止是显式停止意图的延续：同样确保该代次不会被延迟崩溃重启拉起。
        self.commit(&mut inner, |data| {
            let instance = data.instances.get_mut(&id).expect("已校验实例");
            instance.manual_stop_run_id = Some(run_id);
            instance.event_state.pending_restart_at_ms = None;
        })
        .map_err(|error| {
            Fault::unknown(format!(
                "已发送立即终止，但未能持久保存停止意图：{}",
                error.message
            ))
        })?;
        Ok(json!({"accepted":true}))
    }

    fn stop(&self, id: Uuid, kind: Lifecycle, stop_input: Option<&str>) -> Result<(), Fault> {
        let deadline = Instant::now() + STOP_LIMIT;
        let graceful = kind == Lifecycle::StopGracefully;
        let direct_kill = kind == Lifecycle::Kill;
        let mut inner = self.inner.lock().unwrap();
        let mut run = find(&inner.data, id)?.run.clone().expect("已校验运行");
        if !run.state.busy() {
            return if direct_kill {
                Err(Fault::missing("原运行已退出，未发送直接终止"))
            } else {
                Ok(())
            };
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
            use platform::Notification;
            let notification = match (process, session) {
                (Some(process), _) => {
                    // 只串行本代次的通知和强停；等待独立发送进程时不占用实例总锁。
                    let mut target = process.lock().unwrap();
                    drop(inner);
                    let result = target.begin_graceful_stop();
                    drop(target);
                    inner = self.inner.lock().unwrap();
                    result
                }
                (_, Some(session)) => session
                    .begin_graceful_stop(stop_input.map(str::as_bytes))
                    .map(|sent| {
                        if sent {
                            Notification::Sent
                        } else {
                            Notification::Unavailable("此运行没有可用的正常退出通知".into())
                        }
                    }),
                _ => unreachable!(),
            };
            run.error = match notification {
                Ok(Notification::Sent) => None,
                Ok(Notification::Unavailable(reason)) => {
                    not_notified = true;
                    Some(format!("{reason}；可等待程序退出或明确立即终止"))
                }
                Err(error) => Some(format!("未确认已向原程序发出正常退出通知：{error:#}")),
            };
            if run.error.is_some()
                && !inner.forced.contains(&run.run_id)
                && find(&inner.data, id)?.run.as_ref().is_some_and(|current| {
                    current.run_id == run.run_id && current.state == State::Stopping
                })
            {
                self.monitor_update(&mut inner, id, run.clone());
            }
        } else if direct_kill {
            let sent = match (process, session) {
                (Some(process), _) => process.lock().unwrap().force_stop(),
                (_, Some(session)) => session
                    .force_stop()
                    .map_err(|error| Fault::unknown(format!("未确认原 PTY 直接终止：{error:#}")))?,
                _ => false,
            };
            if !sent {
                return Err(Fault::missing("原运行已退出或句柄已关闭，未发送直接终止"));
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
                    let message = match run.error.as_deref() {
                        Some(reason)
                            if run.mode == model::Mode::Native
                                && !inner.forced.contains(&run.run_id) =>
                        {
                            format!("{message}：{reason}")
                        }
                        _ => message.to_owned(),
                    };
                    let mut current = find(&inner.data, id)?.run.clone().expect("已核对运行");
                    current.state = if no_signal {
                        State::Running
                    } else {
                        State::Unknown
                    };
                    current.error = Some(message.clone());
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
        self: &Arc<Self>,
        id: Uuid,
        run_id: Uuid,
        process: Arc<Mutex<platform::Process>>,
        capture: crate::run_logs::RunCapture,
    ) {
        let run = self.wait_exit(id, run_id, &process, capture);
        self.maybe_schedule_crash_restart(id, run);
    }

    fn wait_exit(
        &self,
        id: Uuid,
        run_id: Uuid,
        process: &Arc<Mutex<platform::Process>>,
        capture: crate::run_logs::RunCapture,
    ) -> Run {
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
        run.managed_stdin = false;
        run.exit_code = exit.code;
        run.signal = exit.signal;
        run.error = None;
        let contained_exit = process.lock().unwrap().contained();
        self.monitor_exit(&mut inner, id, run.clone(), contained_exit);
        inner.active.remove(&id);
        self.changed.notify_all();
        run
    }

    fn monitor_exit(&self, inner: &mut Inner, id: Uuid, mut run: Run, contained: bool) {
        if let Err(error) = self.commit(inner, |data| {
            if let Some(usage) = &mut data.jdk_usage
                && (contained || usage.runs.get(&run.run_id) == Some(&None))
            {
                usage.runs.remove(&run.run_id);
            }
            data.update_run(id, run.clone());
        }) {
            // 未持久化确认时保留 pin；不能因退出监控回执丢失而放行清理。
            run.error = Some(format!("实际状态已核实，但持久化失败：{}", error.message));
            inner.data.update_run(id, run);
        }
    }

    fn monitor_update(&self, inner: &mut Inner, id: Uuid, mut run: Run) {
        if let Err(error) = self.commit(inner, |data| data.update_run(id, run.clone())) {
            run.error = Some(format!("实际状态已核实，但持久化失败：{}", error.message));
            inner.data.update_run(id, run);
        }
    }

    fn save_events(&self, input: EventsSaveInput) -> Answer {
        let id = input.instance_id;
        input.events.validate().map_err(Fault::invalid)?;
        let mut inner = self.inner.lock().unwrap();
        writable(&inner)?;
        find(&inner.data, id)?;
        let mut event_state = inner.data.instances[&id].event_state.clone();
        if input.reset_circuit {
            event_state.crash_retries = 0;
            event_state.circuit_open = false;
            event_state.circuit_reason = None;
        }
        // 新策略取代旧的待执行调度；已退出的实例保持现状，是否启动由使用方决定。
        event_state.pending_restart_at_ms = None;
        self.commit(&mut inner, |data| {
            let instance = data.instances.get_mut(&id).expect("已校验实例");
            instance.events = input.events.clone();
            instance.event_state = event_state.clone();
        })?;
        bump_schedule(&mut inner, id);
        Ok(json!({"instanceId":id,"events":input.events,"eventState":event_state}))
    }

    /// 运行已核实退出后判定一次崩溃重启。在途生命周期操作（含正在拉起下一代的重启线程）
    /// 持有 busy 期间不判定，等它记录完本次结果再按最新状态决定。
    fn maybe_schedule_crash_restart(self: &Arc<Self>, id: Uuid, exited_run: Run) {
        if exited_run.state != State::Exited {
            return;
        }
        let mut inner = self.inner.lock().unwrap();
        let deadline = Instant::now() + STOP_LIMIT;
        while inner.busy.contains(&id) && !inner.retiring {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                eprintln!("WARN process-native 实例 {id} 的在途操作未结束，未判定崩溃重启");
                return;
            }
            inner = self.changed.wait_timeout(inner, remaining).unwrap().0;
        }
        if inner.retiring {
            return;
        }
        let Some(instance) = inner.data.instances.get(&id) else {
            return;
        };
        // 显式停止（含立即终止）优先于该代次的任何延迟重启。
        if instance.manual_stop_run_id == Some(exited_run.run_id) {
            return;
        }
        let now = model::now_ms();
        let decision = evaluate_crash(
            &instance.events.crash_restart,
            &instance.event_state,
            &exited_run,
            now,
        );
        let mut event_state = instance.event_state.clone();
        let scheduled = match decision {
            CrashDecision::Ignore => return,
            CrashDecision::CircuitOpen { retries, reason } => {
                event_state.circuit_open = true;
                event_state.circuit_reason = Some(reason.clone());
                event_state.pending_restart_at_ms = None;
                event_state.last_event =
                    Some(crash_record(retries, &exited_run, "circuit_open", reason));
                None
            }
            CrashDecision::ScheduleRestart {
                attempt,
                delay_seconds,
            } => {
                let epoch = bump_schedule(&mut inner, id);
                event_state.pending_restart_at_ms = Some(now + u64::from(delay_seconds) * 1000);
                Some((
                    epoch,
                    attempt,
                    Duration::from_secs(u64::from(delay_seconds)),
                ))
            }
        };
        self.update_events(&mut inner, id, |instance| {
            instance.event_state = event_state.clone();
        });
        drop(inner);
        if let Some((epoch, attempt, delay)) = scheduled {
            let service = Arc::clone(self);
            let crashed = exited_run.clone();
            let spawned = std::thread::Builder::new()
                .name("native-crash-restart".into())
                .spawn(move || service.crash_restart(id, crashed, epoch, attempt, delay));
            if let Err(error) = spawned {
                let message = format!("崩溃重启线程不可用：{error}");
                let mut inner = self.inner.lock().unwrap();
                self.update_events(&mut inner, id, |instance| {
                    instance.event_state.pending_restart_at_ms = None;
                    instance.event_state.last_event = Some(crash_record(
                        attempt,
                        &exited_run,
                        "failed",
                        message.clone(),
                    ));
                });
            }
        }
    }

    fn crash_restart(
        self: &Arc<Self>,
        id: Uuid,
        crashed: Run,
        epoch: u64,
        attempt: u32,
        delay: Duration,
    ) {
        std::thread::sleep(delay);
        let config = {
            let mut inner = self.inner.lock().unwrap();
            let ready = inner.schedule_epochs.get(&id) == Some(&epoch)
                && !inner.retiring
                && !inner.busy.contains(&id)
                && inner.data.instances.get(&id).is_some_and(|instance| {
                    instance.events.crash_restart.enabled
                        && instance.state == State::Exited
                        && instance
                            .run
                            .as_ref()
                            .is_some_and(|run| run.run_id == crashed.run_id)
                        && instance.manual_stop_run_id != Some(crashed.run_id)
                });
            if !ready {
                return;
            }
            inner.busy.insert(id);
            inner
                .data
                .instances
                .get_mut(&id)
                .expect("已核验实例")
                .event_state
                .pending_restart_at_ms = None;
            let config = inner.data.instances[&id].config.clone();
            if let Some(jdk) = config.environment_id.flatten() {
                inner.launching_jdks.insert(id, jdk);
            }
            config
        };
        let outcome = self.start(id, config);
        let mut inner = self.inner.lock().unwrap();
        // 先登记本次次数再放行退出监控：下一代若立即退出，会按更新后的次数判定。
        inner.busy.remove(&id);
        inner.launching_jdks.remove(&id);
        let message = match &outcome {
            Ok(()) => format!("异常退出后第 {attempt} 次自动重启已启动"),
            Err(error) => format!("异常退出后第 {attempt} 次自动重启失败：{}", error.message),
        };
        let result = if outcome.is_ok() {
            "restarted"
        } else {
            "failed"
        };
        self.update_events(&mut inner, id, |instance| {
            instance.event_state.crash_retries = attempt;
            instance.event_state.circuit_open = false;
            instance.event_state.circuit_reason = None;
            instance.event_state.last_event =
                Some(crash_record(attempt, &crashed, result, message.clone()));
        });
        self.changed.notify_all();
    }

    /// Worker 在 Agent 启动后上报 boot_id；同一标识只触发一轮自启动，重复上报直接返回。
    fn handle_agent_boot(self: &Arc<Self>, boot_id: &str) -> Answer {
        let boot_id = boot_id.trim();
        if boot_id.is_empty() {
            return Ok(json!({"triggered":false}));
        }
        let pending = {
            let mut inner = self.inner.lock().unwrap();
            writable(&inner)?;
            if inner.data.last_autostart_boot_id.as_deref() == Some(boot_id) {
                return Ok(json!({"triggered":false}));
            }
            let (mut skipped, mut candidates) = (Vec::new(), Vec::new());
            for instance in inner.data.instances.values() {
                if !instance.events.auto_start.enabled {
                    continue;
                }
                let manually_stopped = std::env::var_os("GSM_GAME_UID").is_some()
                    && instance.run.as_ref().is_some_and(|run| {
                        instance.manual_stop_run_id == Some(run.run_id)
                    });
                if matches!(instance.state, State::Stopped | State::Exited)
                    && !manually_stopped
                    && !inner.busy.contains(&instance.instance_id)
                {
                    candidates.push(instance.instance_id);
                } else {
                    let reason = if manually_stopped {
                        "原运行已手动停止，容器启动时未重开"
                    } else if instance.state == State::Unknown {
                        "实例当前状态未知，未自动启动"
                    } else {
                        "实例已在运行或有在途操作，未重复启动"
                    };
                    skipped.push((instance.instance_id, reason));
                }
            }
            // 去重标识与跳过记录一次提交：回执丢失后同一 boot_id 也不会重复启动。
            self.commit(&mut inner, |data| {
                for (id, reason) in &skipped {
                    data.instances
                        .get_mut(id)
                        .expect("已核验实例")
                        .event_state
                        .last_event = Some(auto_start_record("skipped", (*reason).into()));
                }
                data.last_autostart_boot_id = Some(boot_id.to_owned());
            })?;
            let mut pending = Vec::new();
            for id in candidates {
                let instance = &inner.data.instances[&id];
                let delay =
                    Duration::from_secs(u64::from(instance.events.auto_start.delay_seconds));
                let epoch = bump_schedule(&mut inner, id);
                pending.push((id, delay, epoch));
            }
            pending
        };
        let scheduled = pending.len();
        for (id, delay, epoch) in pending {
            let service = Arc::clone(self);
            let spawned = std::thread::Builder::new()
                .name("native-auto-start".into())
                .spawn(move || service.auto_start(id, epoch, delay));
            if let Err(error) = spawned {
                let message = format!("自启动线程不可用：{error}");
                let mut inner = self.inner.lock().unwrap();
                self.update_events(&mut inner, id, |instance| {
                    instance.event_state.last_event =
                        Some(auto_start_record("failed", message.clone()));
                });
            }
        }
        Ok(json!({"triggered":true,"scheduled":scheduled}))
    }

    fn auto_start(self: &Arc<Self>, id: Uuid, epoch: u64, delay: Duration) {
        std::thread::sleep(delay);
        let config = {
            let mut inner = self.inner.lock().unwrap();
            let ready = inner.schedule_epochs.get(&id) == Some(&epoch)
                && !inner.retiring
                && !inner.busy.contains(&id)
                && inner.data.instances.get(&id).is_some_and(|instance| {
                    instance.events.auto_start.enabled
                        && matches!(instance.state, State::Stopped | State::Exited)
                });
            if !ready {
                return;
            }
            inner.busy.insert(id);
            let config = inner.data.instances[&id].config.clone();
            if let Some(jdk) = config.environment_id.flatten() {
                inner.launching_jdks.insert(id, jdk);
            }
            config
        };
        let outcome = self.start(id, config);
        let mut inner = self.inner.lock().unwrap();
        inner.busy.remove(&id);
        inner.launching_jdks.remove(&id);
        let record = match &outcome {
            Ok(()) => auto_start_record("started", "Agent 启动后已自动启动".into()),
            Err(error) => auto_start_record(
                "failed",
                format!("Agent 启动后自动启动失败：{}", error.message),
            ),
        };
        self.update_events(&mut inner, id, |instance| {
            instance.event_state.last_event = Some(record);
        });
        self.changed.notify_all();
    }

    /// 后台调度没有调用方可回执：事件状态写盘失败时保留内存中的最新判定并告警，
    /// 下一次成功提交会一并落盘。
    fn update_events(&self, inner: &mut Inner, id: Uuid, update: impl FnOnce(&mut Instance)) {
        let mut next = inner.data.clone();
        if let Some(instance) = next.instances.get_mut(&id) {
            update(instance);
        }
        if let Err(error) = store::persist(&self.path, &next) {
            eprintln!("WARN process-native 实例 {id} 的事件状态未能持久化：{error:#}",);
        }
        inner.data = next;
    }
}

fn verify_resources(config: &model::Config) -> Result<(), Fault> {
    config.validate_limits().map_err(Fault::invalid)?;
    if let Some(cores) = &config.cpu_cores {
        platform::verify_cpu_cores(cores)
            .map_err(|error| Fault::unavailable(format!("无法绑定 CPU：{error:#}")))?;
    }
    Ok(())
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
fn bump_schedule(inner: &mut Inner, id: Uuid) -> u64 {
    let epoch = inner.schedule_epochs.entry(id).or_insert(0);
    *epoch += 1;
    *epoch
}
fn crash_record(attempt: u32, exited: &Run, outcome: &str, message: String) -> EventRecord {
    EventRecord {
        kind: CRASH_RESTART_EVENT.into(),
        at_ms: model::now_ms(),
        outcome: outcome.into(),
        attempt: Some(attempt),
        exit_code: exited.exit_code,
        signal: signal_label(exited),
        message,
    }
}
fn auto_start_record(outcome: &str, message: String) -> EventRecord {
    EventRecord {
        kind: AUTO_START_EVENT.into(),
        at_ms: model::now_ms(),
        outcome: outcome.into(),
        attempt: None,
        exit_code: None,
        signal: None,
        message,
    }
}
fn find(data: &Data, id: Uuid) -> Result<&Instance, Fault> {
    data.instances
        .get(&id)
        .ok_or_else(|| Fault::missing("实例不存在"))
}
pub fn fingerprint(input: &impl serde::Serialize) -> Result<String, Fault> {
    Ok(hex::encode(Sha256::digest(
        serde_json::to_vec(input).map_err(Fault::internal)?,
    )))
}
fn task_key(key: Option<String>) -> Result<String, Fault> {
    key.filter(|key| !key.is_empty() && key.len() <= 128)
        .ok_or_else(|| Fault::invalid("此操作必须从宿主持久任务派发"))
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
struct EventsSaveInput {
    instance_id: Uuid,
    events: crate::events::EventPolicy,
    #[serde(default)]
    reset_circuit: bool,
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
mod event_tests;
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
            cpu_cores: None,
            environment_id: None,
            cols: None,
            rows: None,
            stop_on_stdin_eof: false,
            managed_stdin: None,
        };
        let saved = service
            .save(
                Save {
                    instance_id: None,
                    create_id: None,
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
    fn create_id_is_create_only_and_reconciles_by_instance_get() {
        use gsm_steam_maintenance::{Lease, Scope, Store};

        let root = tempfile::tempdir().unwrap();
        let service = Arc::new(Service::open(root.path(), Uuid::new_v4(), false).unwrap());
        let invoke = |action, input| service.invoke(action, input, None, true);
        let id = Uuid::new_v4();
        let work = root.path().join("work");
        std::fs::create_dir(&work).unwrap();
        let other = root.path().join("other");
        std::fs::create_dir(&other).unwrap();
        let legacy = json!({"name":"legacy","config":{"mode":"pty","program":"fixture.exe","args":[],"cwd":work}});
        let save = |input| invoke("instance.save", input);
        let get = || invoke("instance.get", json!({"instanceId":id}));
        let invalid = |input| {
            assert!(matches!(
                save(input).unwrap_err().code,
                CallCode::InvalidArgument
            ))
        };
        let mut request = legacy.clone();
        for bad in [json!(Uuid::nil()), json!("bad"), json!(null), json!(17)] {
            request["createId"] = bad;
            invalid(request.clone());
        }
        request["createId"] = json!(id);
        request["instanceId"] = json!(null);
        invalid(request.clone());
        request.as_object_mut().unwrap().remove("instanceId");
        request["config"]["program"] = json!("");
        invalid(request.clone());
        request["config"] = legacy["config"].clone();

        let maintenance = Store::new(root.path());
        for (instance, path) in [(Some(id), &other), (None, &work)] {
            let target = Scope::capture(path).unwrap();
            let task = Uuid::new_v4();
            maintenance
                .lock()
                .unwrap()
                .claim(Lease {
                    task,
                    instance,
                    scope: target.clone(),
                })
                .unwrap();
            assert!(matches!(
                save(request.clone()).unwrap_err().code,
                CallCode::Unavailable
            ));
            assert!(matches!(get().unwrap_err().code, CallCode::NotFound));
            maintenance.lock().unwrap().release(task, &target).unwrap();
        }

        let ready = std::sync::Barrier::new(3);
        let submit = |name| {
            let mut request = request.clone();
            request["name"] = json!(name);
            ready.wait();
            invoke("instance.save", request)
        };
        let (first, second) = std::thread::scope(|scope| {
            let first = scope.spawn(|| submit("first"));
            let second = scope.spawn(|| submit("second"));
            ready.wait();
            (first.join().unwrap(), second.join().unwrap())
        });
        let (saved, rejected) = match (first, second) {
            (Ok(saved), Err(rejected)) | (Err(rejected), Ok(saved)) => (saved, rejected),
            outcome => panic!("必须只有一次创建成功：{outcome:?}"),
        };
        assert!(matches!(rejected.code, CallCode::InvalidArgument));
        assert_eq!(saved["instanceId"], json!(id));
        assert_eq!(saved["revision"], 1);
        assert_eq!(saved["state"], "stopped");
        assert!(saved["run"].is_null());
        for name in [saved["name"].clone(), json!("changed")] {
            request["name"] = name;
            invalid(request.clone());
        }
        assert_eq!(get().unwrap(), saved);
        assert_eq!(
            fallback(root.path(), "instance.get", json!({"instanceId":id})).unwrap(),
            saved
        );

        let mut old = legacy;
        old["instanceId"] = json!(null);
        let generated = invoke("instance.save", old.clone()).unwrap();
        assert_ne!(generated["instanceId"], json!(id));
        old["instanceId"] = generated["instanceId"].clone();
        old["name"] = json!("edited");
        let edited = invoke("instance.save", old).unwrap();
        assert_eq!(edited["instanceId"], generated["instanceId"]);
        assert_eq!(edited["revision"], 2);
    }

    #[test]
    fn missing_java_survives_legacy_edit_and_blocks_restart_until_explicit_clear() {
        let root = tempfile::tempdir().unwrap();
        let service = Arc::new(Service::open(root.path(), Uuid::new_v4(), false).unwrap());
        let (id, config) = sample(&service);
        let mut request = json!({"name":"java","instanceId":id,"config":config});
        let binding = Uuid::new_v4();
        let mut bad = request.clone();
        bad["config"]["environmentId"] = json!(binding);
        assert!(service.invoke("instance.save", bad, None, true).is_err());
        service
            .inner
            .lock()
            .unwrap()
            .data
            .instances
            .get_mut(&id)
            .unwrap()
            .config
            .environment_id = Some(Some(binding));
        let saved = service
            .invoke("instance.save", request.clone(), None, true)
            .unwrap();
        assert_eq!(saved["config"]["environmentId"], json!(binding));
        assert!(
            service
                .invoke(
                    "instance.environmentCheck",
                    json!({"instanceId":id}),
                    None,
                    true
                )
                .is_err()
        );
        let mut run = Run::starting(&config);
        run.state = State::Running;
        let run_id = run.run_id;
        service
            .inner
            .lock()
            .unwrap()
            .data
            .instances
            .get_mut(&id)
            .unwrap()
            .set_run(run);
        let err = service
            .lifecycle(
                "restart-java".into(),
                Lifecycle::Restart,
                LifecycleInput {
                    instance_id: id,
                    run_id: Some(run_id),
                    stop_input: None,
                },
            )
            .unwrap_err();
        assert!(err.message.contains("已保留原运行"));
        request["config"]["environmentId"] = Value::Null;
        let cleared = service
            .invoke("instance.save", request, None, true)
            .unwrap();
        assert!(cleared["config"].get("environmentId").is_none());
        assert_eq!(cleared["run"]["runId"], json!(run_id));
    }

    #[test]
    fn cpu_cores_preserved_across_concurrent_legacy_edit_until_explicit_clear() {
        let root = tempfile::tempdir().unwrap();
        let service = Arc::new(Service::open(root.path(), Uuid::new_v4(), false).unwrap());
        let (id, config) = sample(&service);
        let mut request = json!({"name":"draft","instanceId":id,"config":config});
        let save = |input| service.invoke("instance.save", input, None, true);
        let mut invalid = request.clone();
        invalid["config"]["cpuCores"] = json!([model::MAX_CORE + 1]);
        assert!(matches!(
            save(invalid).unwrap_err().code,
            CallCode::InvalidArgument
        ));
        let Some(core) =
            (0..=model::MAX_CORE).find(|&core| platform::verify_cpu_cores(&[core]).is_ok())
        else {
            request["config"]["cpuCores"] = json!([0]);
            assert!(matches!(
                save(request).unwrap_err().code,
                CallCode::Unavailable
            ));
            return;
        };
        let ready = std::sync::Barrier::new(2);
        std::thread::scope(|scope| {
            for bind in [true, false] {
                let mut edit = request.clone();
                if bind {
                    edit["config"]["cpuCores"] = json!([f64::from(core)]);
                }
                let ready = &ready;
                scope.spawn(move || {
                    ready.wait();
                    save(edit).unwrap();
                });
            }
        });
        let stored = store::read_data(root.path()).unwrap();
        assert_eq!(stored.instances[&id].config.cpu_cores, Some(vec![core]));
        request["config"]["mode"] = json!("pty");
        assert!(matches!(
            save(request.clone()).unwrap_err().code,
            CallCode::InvalidArgument
        ));
        request["config"]["cpuCores"] = json!([]);
        assert!(save(request).unwrap()["config"].get("cpuCores").is_none());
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
                        create_id: None,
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
            "trap '' INT; touch ready; i=0; while [ \"$i\" -lt 10 ]; do sleep 1; i=$((i+1)); done"
                .into(),
        ];
        config.cwd = Some(root.path().to_str().unwrap().into());
        service
            .save(
                Save {
                    instance_id: Some(id),
                    create_id: None,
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
