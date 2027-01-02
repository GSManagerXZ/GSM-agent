mod command_stop;
mod steam;

pub(crate) use steam::WriterIdentity;

use crate::{
    PLUGIN_ID,
    engine::{
        BindMount, ContainerInspect, CreateConfig, CreateHostConfig, Engine, EngineError,
        EngineInfo, HostLimits, PortBinding,
    },
    limits::check_create_warnings,
    model::*,
    stop_control::StopControl,
    store::{Guard, Store},
};
use chrono::{DateTime, SecondsFormat};
use gsm_plugin_sdk::{TaskClient, TaskSnapshot, TaskState, resource::ResourceLimits};
use serde::Serialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};
use uuid::Uuid;

const NODE: &str = "io.gsm.node";
const PLUGIN: &str = "io.gsm.provider";
const INSTANCE: &str = "io.gsm.instance";
pub(crate) const NONCE: &str = "io.gsm.create";
const CONFIG: &str = "io.gsm.config";
const STOP_SECS: u32 = 10;
const KILL_CONFIRM_LIMIT: std::time::Duration = std::time::Duration::from_secs(3);

pub struct Service {
    pub(crate) store: Store,
    pub(crate) node: Uuid,
    pub(crate) socket: PathBuf,
    pub(crate) resource_permits: tokio::sync::Semaphore,
    pub(crate) stop_control: StopControl,
    pub(crate) captures: std::sync::Mutex<tokio::task::JoinSet<()>>,
    // 内部调度代数：手动启动/停止与事件保存都会递增，使旧的延迟任务失效。
    pub(crate) schedule_epochs: std::sync::Mutex<BTreeMap<Uuid, u64>>,
}

// 仅在读取到当前容器时返回，不写入持久记录，也不从保存配置推断。
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct InstanceView {
    #[serde(flatten)]
    instance: Instance,
    #[serde(skip_serializing_if = "Option::is_none")]
    running_limits: Option<ResourceLimits>,
}

pub struct TerminalTarget {
    pub engine: Engine,
    pub container_id: String,
    pub started_at: String,
    pub active: bool,
    pub exit_code: Option<i32>,
}

impl Service {
    pub fn new(state: &Path, settings: &Settings) -> anyhow::Result<Self> {
        settings.validate()?;
        let store = Store::new(state)?;
        let node = store.node_id()?;
        Ok(Self {
            store,
            node,
            socket: settings.socket_path.clone(),
            resource_permits: tokio::sync::Semaphore::new(crate::resources::MAX_SAMPLERS),
            stop_control: StopControl::default(),
            captures: Default::default(),
            schedule_epochs: std::sync::Mutex::new(BTreeMap::new()),
        })
    }

    /// 递增实例的内部调度代数，使先前派发的延迟启动/重启任务失效。
    pub(crate) fn bump_schedule(&self, id: Uuid) -> u64 {
        let mut epochs = self.schedule_epochs.lock().expect("schedule epochs");
        let epoch = epochs.entry(id).or_insert(0);
        *epoch = epoch.checked_add(1).expect("调度代数耗尽");
        *epoch
    }

    pub(crate) fn schedule_epoch(&self, id: Uuid) -> u64 {
        self.schedule_epochs
            .lock()
            .expect("schedule epochs")
            .get(&id)
            .copied()
            .unwrap_or(0)
    }
    pub async fn startup(&self) -> Result<(), Fault> {
        let guard = self.store.lock()?;
        let mut data = guard.read()?;
        if data.retiring {
            if self.store.has_marker().map_err(Fault::internal)? {
                return Err(Fault::unavailable("Docker 插件尚在退役中"));
            }
            if data.engine.is_some()
                || data.instances.values().any(|e| e.binding.is_some())
                || data.operations.values().any(|o| o.phase.is_some())
            {
                return Err(Fault::unknown("退役标记缺失但仍有 Docker 所有者记录"));
            }
            data.retiring = false;
            guard.write(&data)?;
        }
        if data.engine.is_some() {
            self.engine(&data).await?;
        }
        Ok(())
    }
    pub(crate) fn maintenance_engine(data: &Data) -> Result<Engine, Fault> {
        let binding = data
            .engine
            .as_ref()
            .ok_or_else(|| Fault::unknown("没有已确认的 Engine 地址"))?;
        Engine::new(&binding.socket_path).map_err(unavailable)
    }
    pub(crate) async fn verify_engine(engine: &Engine, data: &Data) -> Result<String, Fault> {
        Ok(Self::probe_engine(engine, data).await?.id)
    }
    async fn probe_engine(engine: &Engine, data: &Data) -> Result<EngineInfo, Fault> {
        let info = engine.probe().await.map_err(unavailable)?;
        if info.id.is_empty() || data.engine.as_ref().is_some_and(|e| e.id != info.id) {
            return Err(Fault::unavailable(
                "当前 socket 不是先前绑定的 Docker Engine",
            ));
        }
        Ok(info)
    }
    pub(crate) async fn engine(&self, data: &Data) -> Result<(Engine, String), Fault> {
        if data
            .engine
            .as_ref()
            .is_some_and(|e| e.socket_path != self.socket)
        {
            return Err(Fault::unavailable(
                "配置的 socket 与已绑定所有者不一致；请恢复原 Engine 地址",
            ));
        }
        let engine = Engine::new(&self.socket).map_err(unavailable)?;
        let id = Self::verify_engine(&engine, data).await?;
        Ok((engine, id))
    }
    pub async fn probe_environment(&self) -> Result<Value, Fault> {
        let probe = async {
            if let Err(e) = tokio::net::UnixStream::connect(&self.socket).await {
                let status = match e.kind() {
                    std::io::ErrorKind::PermissionDenied => "permissionDenied",
                    std::io::ErrorKind::ConnectionRefused => "notRunning",
                    std::io::ErrorKind::NotFound
                        if [
                            "/usr/bin/dockerd",
                            "/usr/local/bin/dockerd",
                            "/usr/sbin/dockerd",
                        ]
                        .iter()
                        .any(|p| Path::new(p).is_file()) =>
                    {
                        "notRunning"
                    }
                    std::io::ErrorKind::NotFound => "notDetected",
                    _ => "unavailable",
                };
                return Ok(
                    json!({"ready":false,"status":status,"reason":format!("未连接到本机 Docker 套接字：{e}；请在统一安装入口检查后刷新")}),
                );
            }
            let (engine, _) = self.engine(&self.store.snapshot()?).await?;
            engine.environment().await.map_err(unavailable)
        };
        match tokio::time::timeout(std::time::Duration::from_secs(3), probe).await {
            Ok(Ok(v)) => Ok(v),
            Ok(Err(e)) => Ok(json!({"ready":false,"status":"unavailable","reason":e.message})),
            Err(_) => Ok(
                json!({"ready":false,"status":"timeout","reason":"Engine 探测超时，请检查服务后刷新"}),
            ),
        }
    }

    pub async fn pull_image(
        &self,
        request: crate::image::Pull,
        ctx: &gsm_plugin_sdk::TaskContext,
    ) -> Result<Value, Fault> {
        request.validate().map_err(Fault::invalid)?;
        let _locks =
            crate::image::lock(self.store.node_state(), &request.reference).map_err(|_| {
                Fault::unavailable("[IMAGE_BUSY] 已有拉取任务或无法加锁，请先查询原任务")
            })?;
        let (engine, id) = self.engine(&self.store.snapshot()?).await?;
        if request
            .engine_id
            .as_ref()
            .is_some_and(|expected| *expected != id)
        {
            return Err(Fault::unavailable(crate::image::ENGINE_CHANGED));
        }
        engine.pull_image(&request, ctx).await.map_err(|e| {
            if e.is_uncertain() {
                Fault::unknown(e.to_string())
            } else {
                unavailable(e)
            }
        })
    }

    pub async fn remove_image(&self, request: crate::image::Remove) -> Result<Value, Fault> {
        use crate::image;
        request.validate().map_err(Fault::invalid)?;
        let _tag = image::lock(self.store.node_state(), &request.reference).map_err(|_| {
            Fault::unavailable("[IMAGE_BUSY] 同标签有在途维护或锁不可用，请先查询原任务")
        })?;
        // 同一跨进程锁从配置检查持有到 Engine 终态确认；旧 Worker 也用此锁保存/启动。
        let guard = self.store.lock().map_err(|_| {
            Fault::unavailable("[IMAGE_BUSY] Docker 实例操作在途或锁不可用，请先查询原任务")
        })?;
        let data = guard
            .read()
            .map_err(|_| Fault::unavailable(image::UNAVAILABLE))?;
        if data.retiring
            || data
                .operations
                .values()
                .any(|op| matches!(op.phase, Some(Phase::Creating)))
        {
            return Err(Fault::unavailable(image::UNAVAILABLE));
        }
        let (engine, id) = self
            .engine(&data)
            .await
            .map_err(|_| Fault::unavailable(image::ENGINE_CHANGED))?;
        if request.engine_id != id {
            return Err(Fault::unavailable(image::ENGINE_CHANGED));
        }
        if crate::steam_helper::image_creating(
            self.store.node_state(),
            &id,
            &request.expected_image_id,
        )
        .map_err(|_| Fault::unavailable(image::UNAVAILABLE))?
        {
            return Err(Fault::unavailable(image::IN_USE));
        }
        let configurations = data
            .instances
            .values()
            .map(|entry| entry.instance.config.image.as_str());
        let result = engine
            .remove_image(&request, configurations)
            .await
            .map_err(|e| match e {
                EngineError::Uncertain(_) => Fault::unknown(image::UNKNOWN),
                EngineError::Protocol(message) => Fault::unavailable(message),
                _ => Fault::unavailable(image::UNAVAILABLE),
            });
        drop(guard);
        result
    }

    pub async fn inspect_image(&self, reference: &str) -> Result<Value, Fault> {
        use crate::image;
        if image::split(reference).is_none() {
            return Err(Fault::invalid("核验镜像需要明确的仓库和标签，请修正后重试"));
        }
        // 只读快照，不创建标签锁；保存时在锁内重新核验，不能用这次结果代替。
        let (engine, engine_id) = self.engine(&self.store.snapshot()?).await?;
        let verified = engine
            .inspect_tag(reference)
            .await
            .map_err(|e| Fault::unavailable(format!("本地镜像核验失败：{e}；请检查环境后刷新")))?
            .ok_or_else(|| Fault::missing(image::MISSING))?;
        Ok(
            json!({"reference":reference,"engineId":engine_id,"id":verified["id"],
            "os":"linux","architecture":"amd64"}),
        )
    }

    pub async fn images(&self) -> Result<Value, Fault> {
        let data = self.store.lock()?.read()?;
        let (engine, _) = self.engine(&data).await?;
        let images: Vec<_> = engine
            .images()
            .await
            .map_err(unavailable)?
            .into_iter()
            .map(|im| json!({"id":im.id,"tags":im.repo_tags}))
            .collect();
        Ok(json!({"images":images}))
    }
    pub(crate) async fn save_with_image(&self, input: Save) -> Result<Value, Fault> {
        use crate::steam_helper::minecraft;
        let (Some(engine_id), Some(image_id)) =
            (&input.expected_engine_id, &input.expected_image_id)
        else {
            if input.expected_engine_id.is_some() || input.expected_image_id.is_some() {
                return Err(Fault::invalid("预期 Engine 和镜像 ID 须成对提交"));
            }
            return self.save(input);
        };
        let reference = input.config.image.as_str();
        let valid_runtime = match reference {
            minecraft::IMAGE => true,
            minecraft::BEDROCK_IMAGE | crate::engine::steam::IMAGE => {
                input.config.mounts.len() == 1
            }
            _ => false,
        };
        let data_mounts: Vec<_> = input
            .config
            .mounts
            .iter()
            .filter(|mount| mount.target == "/data")
            .collect();
        if input.instance_id.is_some()
            || input.create_id.is_none_or(|id| id.is_nil())
            || !valid_runtime
            || input.config.working_dir.as_deref() != Some("/data")
            || data_mounts.len() != 1
            || data_mounts[0].read_only
            || input.config.mounts.iter().any(|mount| {
                let target = Path::new(&mount.target);
                target
                    .components()
                    .any(|part| part == std::path::Component::ParentDir)
                    || (mount.target != "/data"
                        && (target.starts_with("/data") || Path::new("/data").starts_with(target)))
            })
            || !crate::image::valid_engine_id(engine_id)
            || !crate::image::digest(image_id)
        {
            return Err(Fault::invalid(
                "Minecraft 镜像核验需要有效的 createId、运行时标签、Engine 和镜像 ID 以及可写 /data 工作目录挂载；基岩版仅挂载 /data，请核对后重试",
            ));
        }
        let _tag = crate::image::lock(self.store.node_state(), reference)
            .map_err(|_| Fault::invalid(minecraft::UNAVAILABLE))?;
        let guard = self.store.lock()?;
        let data = guard.read()?;
        if input
            .create_id
            .is_some_and(|id| data.instances.contains_key(&id))
        {
            return Err(Fault::invalid(
                "[MC_CREATE_ID_EXISTS] 原 createId 已有实例，未修改定义；请查询原编号",
            ));
        }
        let (engine, id) = self
            .engine(&data)
            .await
            .map_err(|_| Fault::invalid(minecraft::UNAVAILABLE))?;
        if &id != engine_id {
            return Err(Fault::invalid(minecraft::CHANGED));
        }
        minecraft::verified_image(&engine, reference, Some(image_id))
            .await
            .map_err(|error| Fault::invalid(error.message))?;
        self.save_locked(input, guard, data)
    }

    pub(crate) fn save(&self, input: Save) -> Result<Value, Fault> {
        let guard = self.store.lock()?;
        let data = guard.read()?;
        self.save_locked(input, guard, data)
    }

    fn save_locked(
        &self,
        mut input: Save,
        guard: crate::store::Guard,
        mut data: Data,
    ) -> Result<Value, Fault> {
        let verified = input.expected_image_id.is_some();
        HostLimits::requested(&input.config.limits)?;
        if input.name.trim().is_empty() || input.name.len() > 512 {
            return Err(Fault::invalid("实例名称不能为空且不能超过 512 字节"));
        }
        writable(&data)?;
        if let Some(id) = input.create_id {
            if id.is_nil() {
                return Err(Fault::invalid("createId 不能是全零 UUID"));
            }
            if data.instances.contains_key(&id) {
                return Err(Fault::invalid(
                    "createId 对应的实例已存在，未修改定义；请查询原实例",
                ));
            }
        }
        let previous = input
            .instance_id
            .and_then(|id| data.instances.get(&id))
            .map(|entry| &entry.instance.config);
        input.config.merge_placement(previous);
        input.config.validate()?;
        let _maintenance = self.steam_allowed(
            input.instance_id.or(input.create_id),
            previous.into_iter().chain(std::iter::once(&input.config)),
        )?;
        let id = if let Some(id) = input.instance_id {
            let entry = get_mut(&mut data, id)?;
            entry.instance.name = input.name;
            entry.instance.config = input.config;
            entry.instance.revision = entry
                .instance
                .revision
                .checked_add(1)
                .ok_or_else(|| Fault::internal("实例配置版本耗尽"))?;
            id
        } else {
            let id = input.create_id.unwrap_or_else(Uuid::new_v4);
            data.instances.insert(
                id,
                Entry {
                    instance: Instance {
                        instance_id: id,
                        name: input.name,
                        revision: 1,
                        state: State::Stopped,
                        config: input.config,
                        run: None,
                        error: None,
                    },
                    binding: None,
                    history: BTreeMap::new(),
                    events: Default::default(),
                    event_state: Default::default(),
                    manual_stop_run_id: None,
                    last_handled_crash_run_id: None,
                },
            );
            id
        };
        guard.write(&data).map_err(|failure| {
            if verified {
                Fault::unknown(
                    "[MC_SAVE_UNKNOWN] 未确认 Docker 定义已完整保存；请查询原 createId，不要重发",
                )
            } else {
                failure
            }
        })?;
        value(&data.instances[&id].instance)
    }
    pub async fn query(&self, id: Option<Uuid>) -> Result<Value, Fault> {
        let guard = match self.store.lock() {
            Ok(guard) => guard,
            Err(e) if e.is_unavailable() => return snapshot_view(self.store.snapshot()?, id),
            Err(e) => return Err(e),
        };
        let mut data = guard.read()?;
        let ids: Vec<Uuid> = match id {
            Some(id) => {
                get(&data, id)?;
                vec![id]
            }
            None => data.instances.keys().copied().collect(),
        };
        let remote = if !data.retiring && ids.iter().any(|i| data.instances[i].binding.is_some()) {
            Some(self.engine(&data).await)
        } else {
            None
        };
        let mut views = Vec::with_capacity(ids.len());
        for id in ids {
            let mut error = None;
            let mut observed = None;
            if let Some(remote) = &remote
                && data.instances[&id].binding.is_some()
            {
                match remote {
                    Ok((engine, _)) => match self.refresh(engine, &guard, &mut data, id).await {
                        Ok(container) => observed = container,
                        Err(e) => error = Some(e.message),
                    },
                    Err(e) => error = Some(e.message.clone()),
                }
            }
            if let Some(entry) = data.instances.get(&id) {
                let mut view = entry.instance.clone();
                if data.pending_for(id).is_some() && error.is_none() {
                    error = Some("在途操作结果尚未确认".into());
                }
                if let Some(error) = error {
                    view.state = State::Unknown;
                    view.error = Some(error.clone());
                    if let Some(run) = view.run.as_mut() {
                        run.state = State::Unknown;
                        run.error = Some(error);
                    }
                }
                let running_limits = observed
                    .filter(|c| view.state == State::Running && c.state.running)
                    .map(|c| c.limits.reported());
                views.push(InstanceView {
                    instance: view,
                    running_limits,
                });
            }
        }
        match id {
            Some(_) => value(&views.pop().ok_or_else(|| Fault::missing("实例已删除"))?),
            None => Ok(json!({"instances":views})),
        }
    }
    pub async fn operation(&self, task: &str, tasks: &TaskClient) -> Result<Value, Fault> {
        let guard = self.store.lock()?;
        let mut data = guard.read()?;
        let Some(op) = data.operations.get(task).cloned() else {
            drop(guard);
            let snapshot = tasks.get(task).await.map_err(|e| match e.code {
                gsm_plugin_sdk::TaskErrorCode::NotFound => {
                    Fault::missing("该任务没有 Docker 操作记录")
                }
                _ => Fault::unavailable(e.message),
            })?;
            return host_result(&snapshot)
                .unwrap_or_else(|| Err(Fault::unknown("宿主尚无可确认的操作回执")));
        };
        if op.phase.is_some() {
            let (engine, _) = self
                .engine(&data)
                .await
                .map_err(|e| Fault::unknown(e.message))?;
            self.refresh(&engine, &guard, &mut data, op.instance_id)
                .await
                .map_err(|e| Fault::unknown(e.message))?;
        }
        operation_result(&data.operations[task])
    }
    pub async fn lifecycle(
        &self,
        task: &str,
        kind: Lifecycle,
        target: Target,
        tasks: &TaskClient,
    ) -> Result<Value, Fault> {
        if target.instance_id.is_nil()
            || target.run_id.is_some_and(|id| id.is_nil())
            || matches!(kind, Lifecycle::Stop | Lifecycle::Restart | Lifecycle::Kill)
                != target.run_id.is_some()
        {
            return Err(Fault::invalid("实例及运行代次参数不匹配"));
        }
        target.validate_stop_input()?;
        let digest = digest(&(kind, &target))?;
        let guard = self.store.lock()?;
        let mut data = guard.read()?;
        writable(&data)?;
        if let Some(existing) = data.operations.get(task).cloned() {
            if existing.digest != digest {
                return Err(Fault::invalid("同一任务不能更换操作参数"));
            }
            if existing.phase.is_some() {
                let (engine, _) = self
                    .engine(&data)
                    .await
                    .map_err(|e| Fault::unknown(e.message))?;
                self.refresh(&engine, &guard, &mut data, existing.instance_id)
                    .await
                    .map_err(|e| Fault::unknown(e.message))?;
            }
            return operation_result(&data.operations[task]);
        }
        let id = target.instance_id;
        // 持有 Docker 操作锁直到实际派发结束；Steam 预检需取得同一把锁。
        drop(self.steam_allowed(Some(id), [&get(&data, id)?.instance.config])?);
        if !guard.has_result_room(&data)? {
            // 只有宿主已保存同一终态时，才移除插件的副本。宿主不会再次调度终态任务。
            let candidates: Vec<_> = data
                .operations
                .iter()
                .filter(|(_, op)| op.phase.is_none() && op.result.is_some())
                .take(64)
                .map(|(key, _)| key.clone())
                .collect();
            for key in candidates {
                if let Ok(Ok(snapshot)) =
                    tokio::time::timeout(std::time::Duration::from_millis(100), tasks.get(&key))
                        .await
                    && same_receipt(&data.operations[&key], &snapshot)
                {
                    data.operations.remove(&key);
                    if guard.has_result_room(&data)? {
                        break;
                    }
                }
            }
            if !guard.has_result_room(&data)? {
                return Err(Fault::unavailable(
                    "Docker 持久状态没有足够回执空间，未派发任务",
                ));
            }
            guard.write(&data)?;
        }
        if kind == Lifecycle::DeleteKeepData && get(&data, id)?.binding.is_some() {
            return Err(Fault::unavailable(
                "此实例已有容器或未决容器归属，无法保证保留可写层；未删除实例、容器或数据",
            ));
        }
        if matches!(
            kind,
            Lifecycle::Delete | Lifecycle::DeleteKeepData | Lifecycle::DeleteOwned
        ) && get(&data, id)?.binding.is_none()
            && data.pending_for(id).is_none()
        {
            let result = if kind == Lifecycle::DeleteOwned {
                let journals = self.purge_journals(&data, id).await?;
                owned_deleted(id, false, journals)
            } else {
                deleted(id)
            };
            data.instances.remove(&id);
            data.operations.insert(
                task.into(),
                Operation {
                    instance_id: id,
                    digest,
                    phase: None,
                    result: Some(Ok(result.clone())),
                },
            );
            guard.write(&data)?;
            return Ok(result);
        }
        let (engine, engine_id) = self.engine(&data).await?;
        let before = self.refresh(&engine, &guard, &mut data, id).await?;
        if data.pending_for(id).is_some() {
            return Err(Fault::unknown("原操作尚未核实；请查询原任务，不要重新提交"));
        }
        get(&data, id)?;
        self.store.ensure_marker().map_err(Fault::internal)?;
        if data.engine.is_none() {
            data.engine = Some(EngineBinding {
                socket_path: self.socket.clone(),
                id: engine_id,
            });
        }
        data.operations.insert(
            task.into(),
            Operation {
                instance_id: id,
                digest,
                phase: None,
                result: None,
            },
        );
        guard.write(&data)?;
        if kind != Lifecycle::Kill {
            self.mark_intent(&guard, &mut data, kind, &target)?;
        }
        let result = self
            .execute(&guard, &mut data, &engine, task, kind, &target, before)
            .await;
        if data.operations[task].phase.is_some() || data.operations[task].result.is_some() {
            return result;
        }
        data.operations.get_mut(task).expect("task exists").result = Some(result.clone());
        guard
            .write(&data)
            .map_err(|e| Fault::unknown(format!("无法持久化原任务结果：{}", e.message)))?;
        result
    }

    /// 在发出任何停止信号之前登记生命周期意图：非 Start（含重启的停止段与删除）
    /// 标记手动停止的运行代次并作废待重启调度；Start 复位手动停止标记与事件状态。
    fn mark_intent(
        &self,
        guard: &Guard,
        data: &mut Data,
        kind: Lifecycle,
        target: &Target,
    ) -> Result<(), Fault> {
        let id = target.instance_id;
        {
            let entry = get_mut(data, id)?;
            if kind == Lifecycle::Start {
                entry.manual_stop_run_id = None;
                let state = &mut entry.event_state;
                state.crash_retries = 0;
                state.circuit_open = false;
                state.circuit_reason = None;
                state.pending_restart_at_ms = None;
            } else {
                if let Some(run_id) = target.run_id {
                    entry.manual_stop_run_id = Some(run_id);
                }
                entry.event_state.pending_restart_at_ms = None;
            }
        }
        self.bump_schedule(id);
        guard
            .write(data)
            .map_err(|e| Fault::unknown(format!("无法持久化生命周期意图：{}", e.message)))
    }

    #[cfg(test)]
    pub fn mark_manual_stop(&self, id: Uuid, run_id: Uuid) -> Result<(), Fault> {
        let guard = self.store.lock()?;
        let mut data = guard.read()?;
        {
            let entry = get_mut(&mut data, id)?;
            entry.manual_stop_run_id = Some(run_id);
            entry.event_state.pending_restart_at_ms = None;
        }
        self.bump_schedule(id);
        guard.write(&data)?;
        Ok(())
    }

    pub fn events_get(&self, id: Uuid) -> Result<Value, Fault> {
        let guard = self.store.lock()?;
        let data = guard.read()?;
        let entry = get(&data, id)?;
        Ok(json!({
            "instanceId": id,
            "events": entry.events,
            "eventState": entry.event_state,
        }))
    }

    pub fn events_save(
        &self,
        id: Uuid,
        events: crate::events::EventPolicy,
        reset_circuit: bool,
    ) -> Result<Value, Fault> {
        events.validate().map_err(Fault::invalid)?;
        let guard = self.store.lock()?;
        let mut data = guard.read()?;
        writable(&data)?;
        let event_state = {
            let mut state = get(&data, id)?.event_state.clone();
            if reset_circuit {
                state.crash_retries = 0;
                state.circuit_open = false;
                state.circuit_reason = None;
            }
            // 新策略取代旧的待执行调度；已退出的实例保持现状，是否启动由使用方决定。
            state.pending_restart_at_ms = None;
            state
        };
        {
            let entry = get_mut(&mut data, id)?;
            entry.events = events.clone();
            entry.event_state = event_state.clone();
        }
        guard.write(&data)?;
        self.bump_schedule(id);
        Ok(json!({"instanceId":id,"events":events,"eventState":event_state}))
    }

    /// 事件后台任务专用的内部启动：复用容器创建+启动核心路径（含限额与标签校验），
    /// 不绕过在途操作互斥；结果登记在临时操作记录上并在返回前移除。
    pub(crate) async fn start_internal(
        &self,
        id: Uuid,
        reset_events: bool,
    ) -> Result<Value, Fault> {
        let guard = self.store.lock()?;
        let mut data = guard.read()?;
        writable(&data)?;
        drop(self.steam_allowed(Some(id), [&get(&data, id)?.instance.config])?);
        let (engine, engine_id) = self.engine(&data).await?;
        let before = self.refresh(&engine, &guard, &mut data, id).await?;
        if data.pending_for(id).is_some() {
            return Err(Fault::unknown("原操作尚未核实；未启动新容器"));
        }
        self.store.ensure_marker().map_err(Fault::internal)?;
        if data.engine.is_none() {
            data.engine = Some(EngineBinding {
                socket_path: self.socket.clone(),
                id: engine_id,
            });
        }
        let key = format!("events-start-{}", Uuid::new_v4());
        data.operations.insert(
            key.clone(),
            Operation {
                instance_id: id,
                digest: key.clone(),
                phase: None,
                result: None,
            },
        );
        guard.write(&data)?;
        let target = Target {
            instance_id: id,
            run_id: None,
            stop_input: String::new(),
        };
        if reset_events {
            self.mark_intent(&guard, &mut data, Lifecycle::Start, &target)?;
        }
        let result = self
            .execute(
                &guard,
                &mut data,
                &engine,
                &key,
                Lifecycle::Start,
                &target,
                before,
            )
            .await;
        if data
            .operations
            .get(&key)
            .is_some_and(|op| op.phase.is_none())
        {
            data.operations.remove(&key);
            guard
                .write(&data)
                .map_err(|e| Fault::unknown(format!("无法清理临时操作记录：{}", e.message)))?;
        }
        result
    }

    async fn stop_wait(
        &self,
        engine: &Engine,
        data: &Data,
        id: Uuid,
        run_id: Uuid,
        container: &str,
        started_at: &str,
    ) -> Result<(Result<(), EngineError>, bool), Fault> {
        let mut control = self.stop_control.open(id, run_id)?;
        let stop = engine.stop(container, STOP_SECS);
        tokio::pin!(stop);
        let request = tokio::select! {
            biased;
            reply = &mut stop => {
                control.close();
                return Ok((reply, false));
            },
            request = &mut control.receiver => request,
        };
        let Ok(request) = request else {
            return Ok((stop.await, false));
        };
        let (stop_reply, forced) = tokio::join!(stop, async {
            if let Err(error) = self
                .check_control_target(engine, data, id, container, started_at)
                .await
            {
                let _ = request.send(Err(error));
                return Ok(false);
            }
            send_force(engine, container, request).await
        });
        Ok((stop_reply, forced?))
    }

    async fn check_control_target(
        &self,
        engine: &Engine,
        data: &Data,
        id: Uuid,
        container: &str,
        started_at: &str,
    ) -> Result<ContainerInspect, Fault> {
        // 保持原任务的操作锁。重新查原 Engine、完整 ID、标签和精确启动戳。
        engine.check_identity().await.map_err(unavailable)?;
        let hit = self
            .observe(engine, data, id)
            .await?
            .ok_or_else(|| Fault::missing("原容器已不存在，未发送控制"))?;
        if hit.id != container
            || !active(&hit)
            || hit.state.restarting
            || hit.state.dead
            || start_time(&hit.state.started_at)?.as_deref() != Some(started_at)
        {
            return Err(Fault::missing("原运行已退出或切换代次，未发送控制"));
        }
        Ok(hit)
    }

    fn check_storage(&self, id: Uuid, config: &Config) -> Result<(), Fault> {
        crate::storage_gate::check(
            self.store.node_state(),
            id,
            config.mounts.iter().map(|m| m.source.as_str()),
        )
        .map_err(|e| Fault::unavailable(format!("未启动容器：磁盘配额核对失败：{e:#}")))
    }

    async fn execute(
        &self,
        guard: &Guard,
        data: &mut Data,
        engine: &Engine,
        task: &str,
        kind: Lifecycle,
        target: &Target,
        mut current: Option<ContainerInspect>,
    ) -> Result<Value, Fault> {
        let id = target.instance_id;
        let config = get(data, id)?.instance.config.clone();
        let verify_limits = !config.limits.is_empty() || config.cpu_cores.is_some();
        let requested = if matches!(kind, Lifecycle::Start | Lifecycle::Restart) {
            self.check_storage(id, &config)?;
            config.validate()?;
            let requested = HostLimits::requested(&config.limits)?;
            if verify_limits {
                // 重启先检查目标限额，避免停服后才发现新配额无法部署。
                let info = Self::probe_engine(engine, data).await?;
                if config.cpu_cores.is_some() && !info.resource_capabilities.cpu_set {
                    return Err(Fault::unavailable(
                        "Docker Engine 未确认 CPUSet 支持，未启动或重启；请检查节点配置后重试",
                    ));
                }
                requested.require_support(info.resource_capabilities)?;
            }
            requested
        } else {
            HostLimits::default()
        };
        if let Some(run_id) = target.run_id {
            let run = get(data, id)?
                .instance
                .run
                .as_ref()
                .filter(|run| run.run_id == run_id)
                .ok_or_else(|| Fault::missing("目标运行代次不再是当前代次"))?;
            let observed = current
                .as_ref()
                .ok_or_else(|| Fault::missing("目标容器已不存在"))?;
            let stamp = start_time(&observed.state.started_at)?;
            if stamp.as_deref() != Some(&run.started_at) {
                return Err(Fault::unknown("目标运行代次在操作前已变化"));
            }
            if observed.state.restarting || observed.state.dead {
                return Err(Fault::unavailable("容器正在切换状态，不能停止或重启该代次"));
            }
            if kind == Lifecycle::Kill {
                let stamp = run.started_at.clone();
                let container = observed.id.clone();
                self.check_control_target(engine, data, id, &container, &stamp)
                    .await?;
                {
                    let entry = get_mut(data, id)?;
                    entry.manual_stop_run_id = Some(run_id);
                    entry.event_state.pending_restart_at_ms = None;
                }
                phase(
                    guard,
                    data,
                    task,
                    Some(Phase::StopUnconfirmed {
                        container_id: container.clone(),
                    }),
                )?;
                self.bump_schedule(id);
                match engine.kill(&container).await {
                    Ok(()) => (),
                    Err(
                        error @ (EngineError::Invalid(_)
                        | EngineError::Connect(_)
                        | EngineError::Http {
                            status: 400..=499, ..
                        }),
                    ) => {
                        return rejection(guard, data, task, error);
                    }
                    Err(_) => {
                        return Err(Fault::unknown(
                            "Docker 终止回执不明确；同容器不得启动新代次，请核对原任务",
                        ));
                    }
                }
                phase(
                    guard,
                    data,
                    task,
                    Some(Phase::Stopping {
                        started_at: stamp,
                        command: None,
                        kill_run_id: Some(run_id),
                    }),
                )?;
                return tokio::time::timeout(KILL_CONFIRM_LIMIT, async {
                    loop {
                        engine
                            .check_identity()
                            .await
                            .map_err(|error| as_unknown(unavailable(error)))?;
                        self.refresh(engine, guard, data, id)
                            .await
                            .map_err(as_unknown)?;
                        if data.operations[task].phase.is_none() {
                            return operation_result(&data.operations[task]);
                        }
                        tokio::time::sleep(std::time::Duration::from_millis(75)).await;
                    }
                })
                .await
                .unwrap_or_else(|_| {
                    Err(Fault::unknown(
                        "Docker 已受理终止，尚未确认原代次退出；请查询原任务，不要重发",
                    ))
                });
            }
            if !target.stop_input.is_empty() {
                if !active(observed) {
                    if observed.state.status != "exited" {
                        return Err(Fault::unknown("未能核实原运行真实退出；未发送停止命令"));
                    }
                    return stopped_reply(get(data, id)?, false);
                }
                let stamp = run.started_at.clone();
                return self
                    .stop_by_command(guard, data, engine, task, target, observed, &stamp)
                    .await;
            }
            let mut confirmed_forced = false;
            if active(observed) {
                let started_at = run.started_at.clone();
                let container = observed.id.clone();
                phase(
                    guard,
                    data,
                    task,
                    Some(Phase::StopUnconfirmed {
                        container_id: container.clone(),
                    }),
                )?;
                let (reply, forced) = self
                    .stop_wait(engine, data, id, run_id, &container, &started_at)
                    .await?;
                let reply = match reply {
                    Err(EngineError::Http { status: 304, .. }) => Ok(()),
                    other => other,
                };
                if reply.as_ref().is_err_and(|e| !definitive(e)) {
                    return Err(Fault::unknown(
                        "Docker 停止回执不明确；同容器不得启动新代次，请核对原任务",
                    ));
                }
                phase(
                    guard,
                    data,
                    task,
                    Some(Phase::Stopping {
                        started_at: started_at.clone(),
                        command: None,
                        kill_run_id: None,
                    }),
                )?;
                Self::verify_engine(engine, data)
                    .await
                    .map_err(as_unknown)?;
                current = self.observe(engine, data, id).await.map_err(as_unknown)?;
                if let Some(next) = &current {
                    observe_run(get_mut(data, id)?, Some(next)).map_err(as_unknown)?;
                    if start_time(&next.state.started_at)
                        .map_err(as_unknown)?
                        .as_deref()
                        != Some(&started_at)
                    {
                        phase(guard, data, task, None)?;
                        return Err(Fault::unknown("停止期间容器已切换代次；未继续操作"));
                    }
                    if active(next) {
                        if let Err(e) = reply {
                            return rejection(guard, data, task, e);
                        }
                        return Err(Fault::unknown("Engine 未确认原代次退出"));
                    }
                } else {
                    return Err(Fault::unknown("停止期间无法再找到原容器"));
                }
                phase(guard, data, task, None)?;
                confirmed_forced = forced;
                if forced && kind == Lifecycle::Restart {
                    return Err(Fault::unavailable(
                        "原代次已立即终止，未自动启动；请按需重新启动",
                    ));
                }
                if let Err(e) = reply
                    && !forced
                {
                    return Err(Fault::unknown(format!(
                        "原代次已退出，但停止回执未确认：{e}"
                    )));
                }
            }
            if kind == Lifecycle::Stop {
                return stopped_reply(get(data, id)?, confirmed_forced);
            }
        }
        if matches!(kind, Lifecycle::Delete | Lifecycle::DeleteOwned) {
            let container_present = current.is_some();
            let journals = if kind == Lifecycle::DeleteOwned {
                if let Some(observed) = &current {
                    if !stopped(observed) {
                        return Err(Fault::invalid("只允许清理已确认停止的 Docker 实例"));
                    }
                    let mounts = observed.mounts.as_ref().ok_or_else(|| {
                        Fault::unknown("Engine 未提供挂载清单，不能确认全部 Docker 数据的归属")
                    })?;
                    if let Some(mount) = mounts
                        .iter()
                        .find(|m| !matches!(m.kind.as_str(), "bind" | "tmpfs"))
                    {
                        return Err(Fault::unavailable(format!(
                            "容器挂载 {:?} 的数据归属无法核实；未删除容器或实例",
                            mount.destination
                        )));
                    }
                } else if get(data, id)?.binding.is_some() {
                    return Err(Fault::unknown(
                        "找不到曾登记的原容器，无法核实挂载和数据清理结果",
                    ));
                }
                Some(self.purge_journals(data, id).await?)
            } else {
                None
            };
            if let Some(observed) = current {
                self.remove(guard, data, engine, task, id, observed, true)
                    .await
                    .map_err(|mut error| {
                        if let Some(journals) = journals {
                            error.message = format!(
                                "已清理 {journals} 个插件终端目录；容器尚待核对：{}",
                                error.message
                            );
                        }
                        error
                    })?;
            }
            data.instances.remove(&id);
            return Ok(
                journals.map_or_else(|| deleted(id), |n| owned_deleted(id, container_present, n))
            );
        }
        if let Some(observed) = &current {
            if active(observed) {
                if observed.state.restarting {
                    return Err(Fault::unavailable("容器正在重启，尚无可确认的新代次"));
                }
                let entry = get(data, id)?;
                observed.verify_placement(&config)?;
                if verify_limits {
                    if entry
                        .binding
                        .as_ref()
                        .is_some_and(|b| b.resource_unverified)
                    {
                        return Err(Fault::unavailable(
                            "当前容器的创建限额未核实；未修改正在运行的容器",
                        ));
                    }
                    if requested.verify(observed.limits).is_err() {
                        return Err(Fault::unavailable(
                            "当前运行代次的配额与保存配置不符；未热调限，也未重启容器",
                        ));
                    }
                }
                return value(&entry.instance);
            }
        }
        let config_digest = digest(&config)?;
        if let Some(observed) = current.as_ref() {
            if get(data, id)?
                .binding
                .as_ref()
                .is_none_or(|b| b.digest != config_digest || b.resource_unverified)
            {
                self.remove(guard, data, engine, task, id, observed.clone(), false)
                    .await?;
                current = None;
            }
        }
        let container_id = if let Some(observed) = &current {
            observed.id.clone()
        } else {
            let binding = Binding {
                nonce: Uuid::new_v4(),
                digest: config_digest,
                container_id: None,
                resource_unverified: verify_limits,
            };
            let labels = labels(self.node, id, &binding);
            let name = format!("gsm-{}-{}", self.node.simple(), id.simple());
            get_mut(data, id)?.binding = Some(binding);
            phase(guard, data, task, Some(Phase::Creating))?;
            let created = match engine
                .create(&name, &create_config(&config, labels, requested))
                .await
            {
                Ok(id) => id,
                Err(e) => {
                    if definitive(&e) {
                        Self::verify_engine(engine, data)
                            .await
                            .map_err(as_unknown)?;
                    }
                    if definitive(&e)
                        && self
                            .observe(engine, data, id)
                            .await
                            .map_err(as_unknown)?
                            .is_none()
                    {
                        get_mut(data, id)?.binding = None;
                        return rejection(guard, data, task, e);
                    }
                    return Err(Fault::unknown(format!("创建结果未知：{e}")));
                }
            };
            Self::verify_engine(engine, data)
                .await
                .map_err(as_unknown)?;
            let observed = engine
                .inspect(&created.id)
                .await
                .map_err(|e| Fault::unknown(format!("无法核验已创建容器：{e}")))?;
            check_labels(
                self.node,
                id,
                get(data, id)?.binding.as_ref().expect("created binding"),
                &observed,
            )?;
            if observed.id != created.id {
                return Err(Fault::unknown("创建回执与 Inspect 容器 ID 不一致"));
            }
            get_mut(data, id)?
                .binding
                .as_mut()
                .expect("created binding")
                .container_id = Some(created.id.clone());
            current = Some(observed);
            phase(guard, data, task, None)?;
            if verify_limits {
                check_create_warnings(created.warnings.as_deref())?;
            }
            created.id
        };
        let observed = current
            .as_ref()
            .ok_or_else(|| Fault::unknown("未取得启动前的容器配置"))?;
        let prior = start_time(&observed.state.started_at)?;
        if active(observed) {
            return Err(Fault::unknown("启动前容器被其他操作者启动，未继续操作"));
        }
        observed.verify_placement(&config)?;
        if verify_limits {
            requested.verify(observed.limits)?;
            get_mut(data, id)?
                .binding
                .as_mut()
                .expect("confirmed binding")
                .resource_unverified = false;
        }
        let mut capture = crate::terminal::Startup::prepare(engine, observed).await;
        self.check_storage(id, &config)?;
        phase(
            guard,
            data,
            task,
            Some(Phase::Starting {
                before: prior.clone(),
            }),
        )?;
        // 只有原任务派发一次启动。等待 Engine 与对账时也要读，避免大量早期输出堵住启动。
        let (reply, current) = capture
            .during(async {
                let reply = engine.start(&container_id).await;
                Self::verify_engine(engine, data)
                    .await
                    .map_err(as_unknown)?;
                let current = self.observe(engine, data, id).await.map_err(as_unknown)?;
                Ok::<_, Fault>((reply, current))
            })
            .await?;
        if let Some(observed) = current {
            let new = start_time(&observed.state.started_at).map_err(as_unknown)?;
            observe_run(get_mut(data, id)?, Some(&observed)).map_err(as_unknown)?;
            if let (Ok(()), Some(new)) = (&reply, &new) {
                if Some(new) != prior.as_ref() && !observed.state.restarting {
                    phase(guard, data, task, None)?;
                    if let Err(error) = observed.verify_placement(&config) {
                        return Err(Fault::unknown(format!(
                            "已观察到容器新代次，但配置核验失败：{}；请核对原容器，不要重发启动",
                            error.message
                        )));
                    }
                    let instance = &get(data, id)?.instance;
                    if let Some(run) = &instance.run
                        && run.container_id == container_id
                        && run.started_at == *new
                        && matches!(run.state, State::Running | State::Exited)
                    {
                        // phase(None) 已持久保存新代次；在释放操作锁前占用其唯一写者。
                        capture.handoff(self, guard, engine, id, run).await;
                    }
                    return value(instance);
                }
            }
            if new.is_some() && new != prior && !observed.state.restarting {
                phase(guard, data, task, None)?;
                return Err(Fault::unknown(
                    "启动期间观察到新代次，但不能确认由原请求启动",
                ));
            }
            if new == prior && stopped(&observed) {
                if let Err(e) = reply {
                    return rejection(guard, data, task, e);
                }
            }
        }
        Err(Fault::unknown(
            "无法确认启动请求对应的新运行代次，请查询原任务",
        ))
    }

    async fn remove(
        &self,
        guard: &Guard,
        data: &mut Data,
        engine: &Engine,
        task: &str,
        id: Uuid,
        observed: ContainerInspect,
        delete_instance: bool,
    ) -> Result<(), Fault> {
        if active(&observed)
            || observed.state.dead
            || !matches!(observed.state.status.as_str(), "created" | "exited")
        {
            return Err(Fault::invalid("只能删除已确认停止的自有容器"));
        }
        let container_id = observed.id;
        phase(
            guard,
            data,
            task,
            Some(Phase::Removing {
                delete_instance,
                container_id: container_id.clone(),
            }),
        )?;
        let reply = engine.delete(&container_id).await;
        Self::verify_engine(engine, data)
            .await
            .map_err(as_unknown)?;
        match self.observe(engine, data, id).await.map_err(as_unknown)? {
            None if reply.as_ref().is_ok()
                || reply.as_ref().is_err_and(EngineError::is_not_found) =>
            {
                get_mut(data, id)?.binding = None;
                phase(guard, data, task, None)
            }
            None => Err(Fault::unknown("未取得确定删除回执，保留原容器归属，未重发")),
            Some(_) => match reply {
                Err(e) => rejection(guard, data, task, e),
                Ok(()) => Err(Fault::unknown("删除回执成功，但原容器仍存在")),
            },
        }
    }

    pub(crate) async fn verify_inventory(&self, engine: &Engine, data: &Data) -> Result<(), Fault> {
        for cid in engine
            .find_by_label(NODE, &self.node.to_string())
            .await
            .map_err(unavailable)?
        {
            let container = engine.inspect(&cid).await.map_err(unavailable)?;
            if container.labels.get(PLUGIN).map(String::as_str) != Some(PLUGIN_ID) {
                continue;
            }
            let instance = container
                .labels
                .get(INSTANCE)
                .and_then(|v| Uuid::parse_str(v).ok())
                .ok_or_else(|| Fault::unknown("存在缺少实例归属的 Docker 容器"))?;
            let binding = data
                .instances
                .get(&instance)
                .and_then(|e| e.binding.as_ref())
                .ok_or_else(|| Fault::unknown("存在无状态记录的 Docker 容器"))?;
            if container.id != cid || binding.container_id.as_deref() != Some(cid.as_str()) {
                return Err(Fault::unknown("发现未确认归属的 Docker 容器"));
            }
            check_labels(self.node, instance, binding, &container)?;
        }
        Ok(())
    }

    pub(crate) async fn observe(
        &self,
        engine: &Engine,
        data: &Data,
        id: Uuid,
    ) -> Result<Option<ContainerInspect>, Fault> {
        let Some(binding) = &get(data, id)?.binding else {
            return Ok(None);
        };
        let candidates = engine
            .find_by_label(NONCE, &binding.nonce.to_string())
            .await
            .map_err(unavailable)?;
        if candidates.len() > 1
            || candidates.first().is_some_and(|c| {
                binding
                    .container_id
                    .as_ref()
                    .is_some_and(|known| c != known)
            })
        {
            return Err(Fault::unknown("出现重名所有者标记或原容器 ID 发生变化"));
        }
        let Some(container) = binding.container_id.as_ref().or_else(|| candidates.first()) else {
            return Ok(None);
        };
        match engine.inspect(container).await {
            Ok(observed) if observed.id == *container => {
                check_labels(self.node, id, binding, &observed)?;
                Ok(Some(observed))
            }
            Ok(_) => Err(Fault::unknown("Engine 回执与所请求的完整容器 ID 不一致")),
            Err(e)
                if e.is_not_found() && candidates.is_empty() && binding.container_id.is_some() =>
            {
                Ok(None)
            }
            Err(e) => Err(unavailable(e)),
        }
    }

    pub(crate) async fn refresh(
        &self,
        engine: &Engine,
        guard: &Guard,
        data: &mut Data,
        id: Uuid,
    ) -> Result<Option<ContainerInspect>, Fault> {
        if get(data, id)?.binding.is_none() {
            return Ok(None);
        }
        let hit = self.observe(engine, data, id).await?;
        let pending = data.pending_for(id).map(str::to_owned);
        let phase = pending
            .as_ref()
            .and_then(|k| data.operations[k].phase.clone());
        let entry = get_mut(data, id)?;
        let changed = observe_run(entry, hit.as_ref())?;
        let resolved =
            match (&phase, &hit) {
                (Some(Phase::Creating), Some(observed)) => {
                    entry
                        .binding
                        .as_mut()
                        .expect("in-flight binding")
                        .container_id = Some(observed.id.clone());
                    Some(Err(Fault::unknown(
                        "找到了原创建容器，但原启动任务未确认；未重发",
                    )))
                }
                (Some(Phase::Starting { before }), Some(observed))
                    if !observed.state.restarting
                        && start_time(&observed.state.started_at)?
                            .as_ref()
                            .is_some_and(|stamp| Some(stamp) != before.as_ref()) =>
                {
                    Some(Err(Fault::unknown(
                        "已对账新的真实代次，不能确认它由原请求启动",
                    )))
                }
                (
                    Some(Phase::Stopping {
                        started_at,
                        kill_run_id: Some(run_id),
                        ..
                    }),
                    hit,
                ) => match hit {
                    Some(observed) if !observed.state.restarting => {
                        if start_time(&observed.state.started_at)?.as_deref() != Some(started_at) {
                            Some(Err(Fault::unknown(
                                "原容器已换代，不能确认原终止结果；未重发",
                            )))
                        } else if stopped(observed)
                            && observed.state.status == "exited"
                            && entry.instance.run.as_ref().is_some_and(|run| {
                                run.run_id == *run_id && run.state == State::Exited
                            })
                        {
                            Some(stopped_reply(entry, true))
                        } else {
                            None
                        }
                    }
                    None => Some(Err(Fault::unknown(
                        "原容器已不存在，不能确认原终止结果；未重发",
                    ))),
                    _ => None,
                },
                (
                    Some(Phase::Stopping {
                        started_at,
                        command: Some(command),
                        ..
                    }),
                    hit,
                ) => command_stop::reconcile_command(entry, hit.as_ref(), started_at, command)?,
                (
                    Some(Phase::Stopping {
                        started_at,
                        command: None,
                        ..
                    }),
                    Some(observed),
                ) if !observed.state.restarting
                    && start_time(&observed.state.started_at)?
                        .as_ref()
                        .is_some_and(|stamp| !active(observed) || stamp != started_at) =>
                {
                    Some(Err(Fault::unknown(
                        "旧代次已结束或切换，不能确认由原请求停止",
                    )))
                }
                (Some(Phase::StopUnconfirmed { container_id }), None)
                    if entry.binding.as_ref().and_then(|b| b.container_id.as_ref())
                        == Some(container_id) =>
                {
                    // 只有原完整容器 ID 已不存在，迟到的控制才不能伤及新运行。
                    Some(Err(Fault::unknown(
                        "原容器已不存在，仍无法确认旧停止请求的结果",
                    )))
                }
                _ => None,
            };
        if let (Some(key), Some(result)) = (pending, resolved) {
            let op = data.operations.get_mut(&key).expect("pending operation");
            op.phase = None;
            op.result = Some(result);
            guard.write(data)?;
        } else if changed {
            guard.write(data)?;
        }
        Ok(hit)
    }

    async fn purge_journals(&self, data: &Data, id: Uuid) -> Result<usize, Fault> {
        let entry = get(data, id)?;
        if entry.instance.run.as_ref().is_some_and(|r| {
            matches!(
                r.state,
                State::Starting | State::Running | State::Stopping | State::Unknown
            )
        }) {
            return Err(Fault::unavailable("实际运行尚未确认结束，不清理其终端目录"));
        }
        let mut runs: std::collections::BTreeSet<_> = entry.history.keys().copied().collect();
        if let Some(run) = &entry.instance.run {
            runs.insert(run.run_id);
        }
        let directory = self.terminal_dir().to_owned();
        tokio::task::spawn_blocking(move || crate::terminal::purge_instance(&directory, id, &runs))
            .await
            .map_err(|error| Fault::unknown(format!("终端目录清理结果不明：{error}")))?
            .map_err(|error| Fault::unknown(error.to_string()))
    }

    pub fn journal_guard(&self, id: Uuid, run: Uuid) -> Result<Guard, Fault> {
        let guard = self.store.lock()?;
        let data = guard.read()?;
        writable(&data)?;
        let instance = get(&data, id)?;
        if !instance
            .instance
            .run
            .as_ref()
            .is_some_and(|r| r.run_id == run)
            && !instance.history.contains_key(&run)
        {
            return Err(Fault::missing("原运行代次已不存在，不再创建日志"));
        }
        Ok(guard)
    }

    pub fn terminal_dir(&self) -> &Path {
        self.store.terminal()
    }
    pub fn terminal_guard(&self) -> Result<Guard, Fault> {
        self.store.lock()
    }
    pub async fn terminal_target(
        &self,
        instance_id: Uuid,
        run_id: Uuid,
    ) -> Result<TerminalTarget, Fault> {
        let guard = self.terminal_guard()?;
        self.terminal_target_locked(&guard, instance_id, run_id)
            .await
    }
    pub async fn terminal_target_locked(
        &self,
        guard: &Guard,
        instance_id: Uuid,
        run_id: Uuid,
    ) -> Result<TerminalTarget, Fault> {
        let mut data = guard.read()?;
        writable(&data)?;
        let (engine, _) = self.engine(&data).await?;
        self.refresh(&engine, guard, &mut data, instance_id).await?;
        if data.pending_for(instance_id).is_some() {
            return Err(Fault::unavailable("尚未核实当前容器代次"));
        }
        let entry = get(&data, instance_id)?;
        let run = entry
            .instance
            .run
            .as_ref()
            .filter(|r| r.run_id == run_id)
            .or_else(|| entry.history.get(&run_id))
            .ok_or_else(|| Fault::missing("未知的运行代次"))?;
        if run.state == State::Unknown || run.state == State::Starting {
            return Err(Fault::unavailable("无法确认目标运行的终端状态"));
        }
        Ok(TerminalTarget {
            engine,
            container_id: run.container_id.clone(),
            started_at: run.started_at.clone(),
            active: run.state == State::Running,
            exit_code: run.exit_code,
        })
    }
}

pub(crate) fn active(c: &ContainerInspect) -> bool {
    c.state.running || c.state.restarting || c.state.paused
}
pub(crate) fn get(data: &Data, id: Uuid) -> Result<&Entry, Fault> {
    data.instances
        .get(&id)
        .ok_or_else(|| Fault::missing("实例不存在"))
}
pub(crate) fn get_mut(data: &mut Data, id: Uuid) -> Result<&mut Entry, Fault> {
    data.instances
        .get_mut(&id)
        .ok_or_else(|| Fault::missing("实例不存在"))
}
pub(crate) fn writable(data: &Data) -> Result<(), Fault> {
    if data.retiring {
        Err(Fault::unavailable("Docker 插件正在退役，不能修改实例"))
    } else {
        Ok(())
    }
}
fn deleted(id: Uuid) -> Value {
    json!({"instanceId":id,"deleted":true})
}
fn owned_deleted(id: Uuid, container: bool, journal_dirs: usize) -> Value {
    json!({"instanceId":id,"deleted":true,"containerRemoved":container,"journalDirectoriesRemoved":journal_dirs})
}
pub(crate) fn value(v: &impl serde::Serialize) -> Result<Value, Fault> {
    serde_json::to_value(v).map_err(Fault::internal)
}
fn snapshot_view(data: Data, selected: Option<Uuid>) -> Result<Value, Fault> {
    let view = |entry: &Entry| {
        let mut instance = entry.instance.clone();
        let pending = data
            .pending_for(instance.instance_id)
            .and_then(|task| data.operations[task].phase.as_ref());
        let state = match pending {
            Some(Phase::Creating | Phase::Starting { .. }) => State::Starting,
            Some(Phase::Stopping { .. } | Phase::StopUnconfirmed { .. }) => State::Stopping,
            Some(Phase::Removing { .. }) => State::Unknown,
            None if entry.binding.is_some() => State::Unknown,
            None => instance.state,
        };
        if instance.state != state {
            instance.state = state;
            instance.error = Some("Docker 操作持锁，当前仅提供持久快照".into());
        }
        if let Some(run) = &mut instance.run
            && matches!(state, State::Unknown | State::Stopping)
        {
            run.state = state;
        }
        instance
    };
    match selected {
        Some(id) => value(&view(get(&data, id)?)),
        None => Ok(json!({"instances": data.instances.values().map(view).collect::<Vec<_>>()})),
    }
}
pub(crate) fn digest(v: &impl serde::Serialize) -> Result<String, Fault> {
    Ok(hex::encode(Sha256::digest(
        serde_json::to_vec(v).map_err(Fault::internal)?,
    )))
}
fn unavailable(e: EngineError) -> Fault {
    Fault::unavailable(format!("Docker Engine：{e}"))
}
fn as_unknown(e: Fault) -> Fault {
    Fault::unknown(e.message)
}
fn definitive(e: &EngineError) -> bool {
    matches!(
        e,
        EngineError::Invalid(_)
            | EngineError::Connect(_)
            | EngineError::Http {
                status: 400..=599,
                ..
            }
    )
}
async fn send_force(
    engine: &Engine,
    container: &str,
    request: crate::stop_control::Reply,
) -> Result<bool, Fault> {
    let force = match engine.kill(container).await {
        Ok(()) => Ok(()),
        Err(error) if definitive(&error) => Err(unavailable(error)),
        Err(_) => {
            let fault = Fault::unknown("Docker 强停回执不明确；同容器不得启动新代次，请核对原任务");
            let _ = request.send(Err(fault.clone()));
            return Err(fault);
        }
    };
    let forced = force.is_ok();
    let _ = request.send(force);
    Ok(forced)
}
fn stopped_reply(entry: &Entry, forced: bool) -> Result<Value, Fault> {
    let mut reply = value(&entry.instance)?;
    reply["stopMode"] = json!(if forced { "forced" } else { "exited" });
    Ok(reply)
}
pub(crate) fn stopped(c: &ContainerInspect) -> bool {
    !active(c) && !c.state.dead && matches!(c.state.status.as_str(), "created" | "exited")
}
fn rejection<T>(guard: &Guard, data: &mut Data, task: &str, e: EngineError) -> Result<T, Fault> {
    if definitive(&e) {
        let fault = unavailable(e);
        let op = data.operations.get_mut(task).expect("operation exists");
        op.phase = None;
        op.result = Some(Err(fault.clone()));
        guard.write(data).map_err(as_unknown)?;
        Err(fault)
    } else {
        Err(Fault::unknown(format!("Engine 执行结果未确认：{e}")))
    }
}
fn phase(guard: &Guard, data: &mut Data, task: &str, p: Option<Phase>) -> Result<(), Fault> {
    data.operations
        .get_mut(task)
        .expect("operation exists")
        .phase = p;
    guard.write(data).map_err(as_unknown)
}
fn operation_result(op: &Operation) -> Result<Value, Fault> {
    op.result
        .clone()
        .unwrap_or_else(|| Err(Fault::unknown("原任务结果尚未确认；没有重新派发")))
}
fn host_result(snapshot: &TaskSnapshot) -> Option<Result<Value, Fault>> {
    if snapshot.plugin_id != PLUGIN_ID {
        return None;
    }
    match snapshot.state {
        TaskState::Succeeded => snapshot
            .output
            .clone()
            .map(|output| Ok(Value::Object(output))),
        TaskState::Failed => snapshot.error.as_ref().map(|e| Err(Fault::unavailable(e))),
        _ => None,
    }
}
fn same_receipt(op: &Operation, snapshot: &TaskSnapshot) -> bool {
    if op.phase.is_some() {
        return false;
    }
    match (&op.result, host_result(snapshot)) {
        (Some(Ok(local)), Some(Ok(host))) => *local == host,
        (Some(Err(local)), Some(Err(host))) => {
            local.is_unavailable() && local.message == host.message
        }
        _ => false,
    }
}
pub(crate) fn labels(node: Uuid, id: Uuid, binding: &Binding) -> BTreeMap<String, String> {
    [
        (PLUGIN, PLUGIN_ID.to_owned()),
        (NODE, node.to_string()),
        (INSTANCE, id.to_string()),
        (NONCE, binding.nonce.to_string()),
        (CONFIG, binding.digest.clone()),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_owned(), v))
    .collect()
}
pub(crate) fn check_labels(
    node: Uuid,
    id: Uuid,
    binding: &Binding,
    c: &ContainerInspect,
) -> Result<(), Fault> {
    if labels(node, id, binding)
        .iter()
        .any(|(k, v)| c.labels.get(k) != Some(v))
        || !c.tty
        || !c.open_stdin
        || c.stdin_once
        || c.auto_remove
    {
        return Err(Fault::unknown("目标容器的所有权或 TTY 配置与原记录不匹配"));
    }
    Ok(())
}
fn create_config(
    config: &Config,
    labels: BTreeMap<String, String>,
    limits: HostLimits,
) -> CreateConfig {
    let mut port_bindings = BTreeMap::<_, Vec<_>>::new();
    for port in &config.ports {
        port_bindings
            .entry(format!(
                "{}/{}",
                port.container_port,
                port.protocol.as_str()
            ))
            .or_default()
            .push(PortBinding {
                host_ip: port.host_ip.clone().unwrap_or_default(),
                host_port: port.host_port.to_string(),
            });
    }
    let mounts = config
        .mounts
        .iter()
        .map(|mount| BindMount {
            source: mount.source.clone(),
            target: mount.target.clone(),
            read_only: mount.read_only,
        })
        .collect();
    CreateConfig {
        image: config.image.clone(),
        cmd: config.args.clone(),
        env: config
            .env
            .iter()
            .map(|(key, value)| format!("{key}={value}"))
            .collect(),
        working_dir: config.working_dir.clone(),
        labels,
        host_config: CreateHostConfig {
            cpuset_cpus: config.cpuset(),
            network_mode: config.network_mode.unwrap_or_default(),
            steam_data_parent: crate::engine::steam::needs_data_parent(config),
            port_bindings,
            mounts,
            limits,
        },
    }
}
pub(crate) fn start_time(raw: &str) -> Result<Option<String>, Fault> {
    if raw.is_empty() || raw == "0001-01-01T00:00:00Z" {
        return Ok(None);
    }
    DateTime::parse_from_rfc3339(raw)
        .map(|time| Some(time.to_utc().to_rfc3339_opts(SecondsFormat::Nanos, true)))
        .map_err(|_| Fault::unknown("Engine 返回无效的启动时间"))
}
fn timestamp(raw: &str) -> Option<i64> {
    DateTime::parse_from_rfc3339(raw)
        .ok()
        .map(|t| t.timestamp_millis())
        .filter(|n| *n > 0)
}
pub(crate) fn observe_run(
    entry: &mut Entry,
    current: Option<&ContainerInspect>,
) -> Result<bool, Fault> {
    let old = entry
        .instance
        .run
        .as_ref()
        .map(|r| (r.run_id, r.state, r.exit_code, r.error.clone()));
    let old_state = entry.instance.state;
    let next = match current {
        Some(c) if c.state.dead || c.state.restarting => {
            entry.instance.state = State::Unknown;
            None
        }
        Some(c) => match start_time(&c.state.started_at)? {
            Some(started_at) => {
                let run_id = entry
                    .instance
                    .run
                    .as_ref()
                    .filter(|r| r.container_id == c.id && r.started_at == started_at)
                    .map_or_else(Uuid::new_v4, |r| r.run_id);
                let is_active = active(c);
                Some(Run {
                    run_id,
                    mode: Mode::Docker,
                    state: if is_active {
                        State::Running
                    } else {
                        State::Exited
                    },
                    container_id: c.id.clone(),
                    started_at,
                    started_at_ms: timestamp(&c.state.started_at),
                    exited_at_ms: if is_active {
                        None
                    } else {
                        timestamp(&c.state.finished_at)
                    },
                    exit_code: if is_active {
                        None
                    } else {
                        i32::try_from(c.state.exit_code).ok()
                    },
                    error: (!c.state.error.is_empty()).then(|| c.state.error.clone()),
                    oom_killed: !is_active && c.state.oom_killed,
                })
            }
            None if active(c) => return Err(Fault::unknown("运行中容器没有可核验的启动身份")),
            None => {
                entry.instance.state = State::Stopped;
                None
            }
        },
        None => {
            entry.instance.state = State::Stopped;
            None
        }
    };
    if let Some(run) = next {
        if let Some(mut previous) = entry.instance.run.take() {
            if previous.run_id != run.run_id {
                if previous.state != State::Exited {
                    previous.state = State::Exited;
                    previous.error = Some("旧代次退出事实不可恢复".into());
                }
                entry.history.insert(previous.run_id, previous);
            }
        }
        entry.instance.state = run.state;
        entry.instance.run = Some(run);
    } else if let Some(run) = entry.instance.run.as_mut() {
        if entry.instance.state == State::Unknown && run.state != State::Exited {
            run.state = State::Unknown;
        }
        if entry.instance.state == State::Stopped && run.state != State::Exited {
            run.state = State::Exited;
            run.error = Some("原容器已不存在或未运行，退出码不可核实".into());
        }
    }
    Ok(old_state != entry.instance.state
        || old
            != entry
                .instance
                .run
                .as_ref()
                .map(|r| (r.run_id, r.state, r.exit_code, r.error.clone())))
}

#[cfg(test)]
#[path = "tests_reconcile.rs"]
mod tests;
#[cfg(test)]
#[path = "tests_stop_command.rs"]
mod tests_stop_command;
