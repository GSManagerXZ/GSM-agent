mod bridge_routing;
mod config_file;
mod dependencies;
#[cfg(any(target_os = "linux", test))]
pub(crate) mod image;
mod owners;
mod plan;
pub(crate) mod plugin_config;
mod reload;
mod task_routing;
#[cfg(test)]
mod tests;

pub use dependencies::{DependencyError, DependencyErrorKind};
pub use plan::preflight;

use crate::plugin_release::{ArchiveSelection, StagedPlugins};
use crate::store::{Manifest, Package, Snapshot, Store, check_compatibility};
use crate::tasks::{TaskStore, WorkerTasks};
use crate::worker::{InvokeError, StopOutcome, Worker, stream};
use anyhow::{Context, Result, bail, ensure};
use gsm_plugin_sdk::{Object, StreamError, StreamMethod};
use gsm_release_package::policy::{require_plugin_mode, try_payload_lock};
use gsm_runtime_log::Log;
use rutis::host::{CtxHost, FiberView};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{
    Arc, Mutex as StdMutex, RwLock,
    atomic::{AtomicBool, Ordering},
};
use std::time::Duration;
use tokio::sync::{Mutex, Notify};

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", tag = "operation")]
pub enum Change {
    ApplyArchive {
        selection: ArchiveSelection,
    },
    #[serde(skip)]
    ApplyAuthorized {
        packages: BTreeMap<PathBuf, String>,
    },
    #[cfg(test)]
    #[serde(skip)]
    Apply {
        packages: Vec<PathBuf>,
    },
    Reload {
        id: String,
    },
    Rollback {
        id: String,
    },
    Uninstall {
        id: String,
    },
    Restore {
        snapshot: Snapshot,
    },
    SetEnabled {
        id: String,
        enabled: bool,
    },
    ForceStop {
        id: String,
        generation: u64,
    },
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PluginStatus {
    pub plugin_id: String,
    pub plugin_version: String,
    pub digest: String,
    pub generation: Option<u64>,
    #[serde(default)]
    pub worker_generation: Option<u64>,
    pub ready: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub custom_reload: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config_path: Option<PathBuf>,
    pub actions: Vec<gsm_plugin_sdk::Action>,
    #[serde(default)]
    pub async_actions: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cooperative_actions: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub streaming_methods: Vec<StreamMethod>,
    pub manifest: Manifest,
    pub enabled: bool,
    pub stopping_generations: Vec<u64>,
    pub uninstall_pending: bool,
    pub problem: Option<String>,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Status {
    pub plugins: Vec<PluginStatus>,
}

#[derive(Default)]
struct Visible {
    snapshot: Snapshot,
    current: BTreeMap<String, Arc<Generation>>,
    stopping: BTreeMap<String, BTreeMap<u64, Arc<Generation>>>,
    problems: BTreeMap<String, String>,
    shutting_down: bool,
}

struct Generation {
    number: u64,
    worker: Worker,
    view: FiberView,
    observing_exit: AtomicBool,
}

pub struct Runtime {
    visible: RwLock<Visible>,
    mutation: Mutex<()>,
    routing_changed: Notify,
    task_store: TaskStore,
    pub(crate) task_progress: crate::tasks::Progress,
    bridge: crate::worker::bridge::Hub,
    task_wake: Notify,
    task_submit: Mutex<()>,
    store: Store,
    log: Log,
    boot_id: String,
    pub(crate) container_managed: bool,
    root: rutis::Ctx,
}

pub enum RouteError {
    Missing,
    Invoke(InvokeError),
}

pub enum StreamRouteError {
    Unsupported,
    UnknownProvider,
    Worker(StreamError),
}

impl Runtime {
    #[cfg(test)]
    pub async fn open(state: &Path, log: Log) -> Result<Arc<Self>> {
        Self::open_with_boot_id(state, uuid::Uuid::new_v4().to_string(), log).await
    }

    pub async fn open_with_boot_id(state: &Path, boot_id: String, log: Log) -> Result<Arc<Self>> {
        Self::open_snapshot(state, boot_id, log, Store::new(state).load()?, false).await
    }

    async fn open_snapshot(
        state: &Path,
        boot_id: String,
        log: Log,
        snapshot: Snapshot,
        container_managed: bool,
    ) -> Result<Arc<Self>> {
        let store = Store::new(state);
        let task_store = TaskStore::open(state.join("tasks.sqlite3"))
            .await
            .map_err(|error| anyhow::anyhow!("打开任务数据库失败：{}", error.message))?;
        let sink_log = log.clone();
        let root = rutis::Ctx::root_with_sink(
            tokio::runtime::Handle::current(),
            Arc::new(move |err| sink_log.warn(format!("rutis: {err}"))),
        );
        let runtime = Arc::new(Self {
            visible: RwLock::new(Visible {
                snapshot: snapshot.clone(),
                ..Visible::default()
            }),
            mutation: Mutex::new(()),
            routing_changed: Notify::new(),
            task_store,
            task_progress: Default::default(),
            bridge: Default::default(),
            task_wake: Notify::new(),
            task_submit: Mutex::new(()),
            store,
            log,
            boot_id,
            container_managed,
            root,
        });
        let recovery_store = runtime.store.clone();
        let installed: Vec<_> = snapshot.plugins.keys().cloned().collect();
        let blocked_configs = tokio::task::spawn_blocking(move || {
            installed
                .into_iter()
                .filter_map(|id| {
                    config_file::recover(&recovery_store.plugin_config_path(&id))
                        .err()
                        .map(|error| (id, error))
                })
                .collect::<BTreeMap<_, _>>()
        })
        .await
        .context("插件配置恢复检查异常退出")?;
        for (id, error) in &blocked_configs {
            let error = anyhow::anyhow!(
                "未完成的插件配置未能恢复，请保留原配置备份并在节点本机核对：{error:#}"
            );
            runtime.set_problem(id, &error);
            runtime.log.warn(format!("plugin={id} {error:#}"));
        }
        let graph = dependencies::graph(&snapshot);
        let (order, unresolved) = dependencies::topology(&graph);
        for id in order {
            if !graph[id].enabled || blocked_configs.contains_key(id) {
                continue;
            }
            let result = async {
                dependencies::edges(&graph, graph[id])?;
                let ready = runtime.visible.read().unwrap().ready_ids();
                dependencies::require_ready(graph[id], |dep| ready.contains(dep))?;
                runtime.start(&snapshot.plugins[id].active, false).await
            }
            .await;
            match result {
                Ok(generation) => {
                    runtime
                        .visible
                        .write()
                        .unwrap()
                        .current
                        .insert(id.to_owned(), generation);
                }
                Err(error) => {
                    runtime
                        .log
                        .error(format!("could not restore plugin={id}: {error:#}"));
                    runtime.set_problem(id, &error);
                }
            }
        }
        for id in unresolved {
            if graph[id].enabled {
                runtime.set_problem(
                    id,
                    &anyhow::anyhow!("plugin blocked by a required dependency cycle"),
                );
            }
        }
        Ok(runtime)
    }

    async fn start(
        self: &Arc<Self>,
        package: &Package,
        private_config: bool,
    ) -> Result<Arc<Generation>> {
        check_compatibility(&package.manifest)?;
        let binary = self.store.verify(package)?;
        let number = self.store.next_generation()?;
        let launch = Arc::new(StdMutex::new(None));
        let view = self.root.plugin(WorkerAdapter {
            binary,
            package: package.clone(),
            number,
            launch: launch.clone(),
            log: self.log.clone(),
            store: self.store.clone(),
            private_config,
            tasks: WorkerTasks::new(self, package.manifest.plugin_id.clone(), number),
            boot_id: self.boot_id.clone(),
        });
        let running = view.running(Duration::from_secs(10)).await;
        let checked = match launch.lock().unwrap().take() {
            Some(Ok(worker)) if running.is_ok() && worker.is_alive() => Ok(worker),
            Some(Ok(_)) => Err(anyhow::anyhow!("candidate worker did not remain ready")),
            Some(Err(error)) => Err(anyhow::anyhow!("{error}")),
            None => running
                .map_err(|error| anyhow::anyhow!("{error}"))
                .and_then(|_| Err(anyhow::anyhow!("Rutis adapter ready without a worker"))),
        };
        match checked {
            Ok(worker) => {
                self.log.info(format!(
                    "plugin={} version={} generation={number} Rutis ready",
                    package.manifest.plugin_id, package.manifest.version
                ));
                Ok(Arc::new(Generation {
                    number,
                    worker,
                    view,
                    observing_exit: AtomicBool::new(false),
                }))
            }
            Err(error) => {
                let _ = view.dispose().await;
                Err(error)
            }
        }
    }

    pub fn status(&self) -> Status {
        self.visible.read().unwrap().status()
    }

    pub fn snapshot(&self) -> Snapshot {
        self.visible.read().unwrap().snapshot.clone()
    }

    pub fn check_install(&self, manifest: &Manifest) -> Result<()> {
        let shown = self.visible.read().unwrap();
        let enabled = plan::check_candidate(&shown.snapshot, manifest)?;
        if enabled {
            let ready = shown.ready_ids();
            dependencies::require_ready(
                dependencies::Item {
                    manifest,
                    enabled,
                    uninstall_pending: false,
                },
                |id| ready.contains(id),
            )?;
        }
        Ok(())
    }

    pub fn open_stream(
        &self,
        provider: &str,
        method: StreamMethod,
        payload: Vec<u8>,
    ) -> Result<stream::PendingOpen, StreamRouteError> {
        let shown = self.visible.read().unwrap();
        if let Some(active) = shown.current.get(provider)
            && active.worker.streaming_methods.contains(&method)
        {
            return if shown.is_ready(provider) {
                active
                    .worker
                    .open_stream(method, payload)
                    .map_err(StreamRouteError::Worker)
            } else {
                Err(StreamRouteError::Worker(stream::unavailable()))
            };
        }
        if shown
            .snapshot
            .plugins
            .get(provider)
            .is_some_and(|item| item.enabled)
            && !shown.is_ready(provider)
        {
            return Err(StreamRouteError::Worker(stream::unavailable()));
        }
        if shown.current.iter().any(|(id, entry)| {
            entry.worker.streaming_methods.contains(&method) && shown.is_ready(id)
        }) {
            Err(StreamRouteError::UnknownProvider)
        } else {
            Err(StreamRouteError::Unsupported)
        }
    }

    pub fn has_unique_stream_provider(&self, method: StreamMethod) -> bool {
        self.visible
            .read()
            .unwrap()
            .unique_stream_provider(method)
            .is_some()
    }

    pub fn open_unique_stream(
        &self,
        method: StreamMethod,
        payload: Vec<u8>,
    ) -> Result<stream::PendingOpen, StreamRouteError> {
        // 选路、核对就绪和入队受同一把读锁保护，换代后不再发送给旧 Worker。
        let shown = self.visible.read().unwrap();
        let active = shown
            .unique_stream_provider(method)
            .ok_or(StreamRouteError::Unsupported)?;
        active
            .worker
            .open_stream(method, payload)
            .map_err(StreamRouteError::Worker)
    }

    pub async fn invoke(
        &self,
        plugin: &str,
        action: String,
        request_id: String,
        input: Object,
    ) -> Result<(String, u64, Object), RouteError> {
        let (version, generation, reply) = {
            // 在持有路由读锁时入队；切换提交后不会再分派到旧代次。
            let shown = self.visible.read().unwrap();
            let Some(item) = shown.snapshot.plugins.get(plugin) else {
                return Err(RouteError::Missing);
            };
            let Some(active) = shown.current.get(plugin).filter(|_| shown.is_ready(plugin)) else {
                return Err(RouteError::Invoke(InvokeError::Unavailable));
            };
            if !active
                .worker
                .actions
                .iter()
                .any(|entry| entry.name == action)
            {
                return Err(RouteError::Missing);
            }
            if active.worker.async_actions.contains(&action) {
                return Err(RouteError::Invoke(InvokeError::Unavailable));
            }
            let reply = active
                .worker
                .enqueue(request_id, action, input)
                .map_err(RouteError::Invoke)?;
            (item.active.manifest.version.clone(), active.number, reply)
        };
        let output = reply
            .await
            .map_err(|_| RouteError::Invoke(InvokeError::Unknown))?
            .map_err(RouteError::Invoke)?;
        Ok((version, generation, output))
    }

    pub async fn change(self: &Arc<Self>, change: Change) -> Result<Status> {
        // 已受理的操作属于节点，不能因请求方断连而取消到一半。
        let runtime = self.clone();
        tokio::spawn(async move { runtime.execute(change).await })
            .await
            .context("plugin lifecycle task terminated; query state before retrying")?
    }

    pub(crate) async fn apply_selected(
        self: &Arc<Self>,
        staged: StagedPlugins,
        preview: BTreeMap<String, Option<String>>,
    ) -> Result<Status> {
        let _serialization = self.mutation.lock().await;
        {
            let mut visible = self.visible.write().unwrap();
            ensure!(!visible.shutting_down, "Agent 正在停止");
            for (id, expected) in &preview {
                let actual = visible
                    .snapshot
                    .plugins
                    .get(id)
                    .map(|item| &item.active.digest);
                ensure!(
                    actual == expected.as_ref(),
                    "插件 {id} 在预览之后改变；请重新预览"
                );
            }
            visible.prune_stopping();
        }
        self.apply_staged(&staged).await
    }

    async fn apply_staged(self: &Arc<Self>, staged: &StagedPlugins) -> Result<Status> {
        if self.container_managed {
            staged.require_container_update()?;
        }
        self.apply_checked(
            Change::ApplyAuthorized {
                packages: staged.sources(),
            },
            false,
            Some(staged),
        )
        .await
    }

    pub(crate) fn state_directory(&self) -> &Path {
        self.store.state_directory()
    }

    async fn execute(self: &Arc<Self>, change: Change) -> Result<Status> {
        let change = match change {
            Change::ForceStop { id, generation } => return self.force_stop(&id, generation).await,
            change => change,
        };
        let staged = if let Change::ApplyArchive { selection } = &change {
            let selection = selection.clone();
            let state = self.state_directory().to_owned();
            Some(tokio::task::spawn_blocking(move || selection.stage(&state)).await??)
        } else {
            None
        };
        let _serialization = self.mutation.lock().await;
        {
            let mut visible = self.visible.write().unwrap();
            ensure!(!visible.shutting_down, "Agent is stopping");
            visible.prune_stopping();
        }
        if let Change::Reload { id } = &change {
            return self.reload_plugin(id, false).await;
        }
        if let Some(staged) = staged {
            self.apply_staged(&staged).await
        } else {
            self.apply_change(change, false).await
        }
    }

    // 调用者持有生命周期写锁，允许重载在同一操作中复用启用路径。
    async fn apply_change(
        self: &Arc<Self>,
        change: Change,
        private_config: bool,
    ) -> Result<Status> {
        self.apply_checked(change, private_config, None).await
    }

    async fn apply_checked(
        self: &Arc<Self>,
        change: Change,
        private_config: bool,
        staged: Option<&StagedPlugins>,
    ) -> Result<Status> {
        let _payload = payload_change(&change)
            .then(|| payload_write(self.state_directory()))
            .transpose()?;
        let authorize = || staged.map_or(Ok(()), |item| item.authorize(self.state_directory()));
        authorize()?;
        let old = self.snapshot();
        let removed = uninstall_target(&change);
        let plan = plan::plan(&self.store, &old, change)?;
        let next = plan.next;
        // 回滚和恢复也不能让镜像固定的执行器配上另一份文件插件。
        if self.container_managed {
            let id = gsm_release_package::maintenance::FILE_BUNDLE[0];
            ensure!(
                old.plugins
                    .get(id)
                    .map(|item| (&item.active, item.uninstall_pending))
                    == next
                        .plugins
                        .get(id)
                        .map(|item| (&item.active, item.uninstall_pending)),
                "{}",
                crate::plugin_release::FILE_PAIR_REQUIRED
            );
        }
        prepare_owner_removal(&self.store, &old, &next, removed.as_deref()).await?;
        let graph = dependencies::graph(&next);
        let (order, _) = dependencies::topology(&graph);
        let needed: BTreeSet<_> = {
            let visible = self.visible.read().unwrap();
            order
                .iter()
                .copied()
                .filter(|&id| {
                    graph[id].enabled
                        && (old.plugins.get(id).is_none_or(|entry| {
                            !entry.enabled || entry.active != next.plugins[id].active
                        }) || (plan.recover.contains(id) && !visible.is_ready(id)))
                })
                .collect()
        };
        let mut candidates = BTreeMap::new();
        let staged: Result<()> = async {
            for id in order.iter().copied().filter(|id| needed.contains(id)) {
                authorize()?;
                // 尚未完成的交互停机不能通过重新启用绕过。
                if !self.visible.read().unwrap().is_ready(id) {
                    ensure!(
                        self.stopping(id).is_empty(),
                        "complete the old Worker stop before starting {id}"
                    );
                }
                let ready = self.prospective_ready(&graph, &order, &needed, &candidates);
                dependencies::require_ready(graph[id], |dep| ready.contains(dep))?;
                candidates.insert(
                    id.to_owned(),
                    self.start(&next.plugins[id].active, private_config)
                        .await
                        .with_context(|| format!("activate plugin {id}"))?,
                );
            }
            let ready = self.prospective_ready(&graph, &order, &needed, &candidates);
            for &id in &needed {
                dependencies::require_ready(graph[id], |dep| ready.contains(dep))?;
                ensure!(
                    ready.contains(id),
                    "candidate {id} exited before version switch"
                );
            }
            if next != old {
                authorize()?;
                self.store.save(&next)?;
            }
            Ok(())
        }
        .await;
        if let Err(error) = staged {
            for id in order.iter().rev() {
                if let Some(candidate) = candidates.remove(*id) {
                    self.dispose_bounded(id, &candidate).await;
                }
            }
            return Err(error.context("change was not activated; previous routes retained"));
        }
        let replaced = {
            let mut visible = self.visible.write().unwrap();
            let ids: Vec<_> = visible
                .current
                .keys()
                .filter(|id| {
                    !next.plugins.get(*id).is_some_and(|entry| entry.enabled)
                        || candidates.contains_key(*id)
                })
                .cloned()
                .collect();
            let replaced: Vec<_> = ids
                .into_iter()
                .filter_map(|id| visible.retire(&id).map(|generation| (id, generation)))
                .collect();
            for id in candidates.keys() {
                visible.problems.remove(id);
            }
            visible.current.append(&mut candidates);
            visible
                .problems
                .retain(|id, _| next.plugins.contains_key(id));
            visible.snapshot = next;
            replaced
        };
        self.routing_changed.notify_waiters();
        for (id, generation) in replaced {
            if plan.interactive_stop.as_deref() != Some(&id) {
                let runtime = self.clone();
                tokio::spawn(async move {
                    runtime.dispose_bounded(&id, &generation).await;
                });
            }
        }
        if let Some(id) = plan.interactive_stop {
            if let Err(error) = self.stop_interactive(&id).await {
                self.set_problem(&id, &error);
                return Err(error).with_context(|| {
                    format!("plugin {id} disabled; Worker stop did not complete normally")
                });
            }
            if plan.uninstall.is_some() {
                let mut copy = self.snapshot();
                if let Err(error) = plan::complete_uninstall(&self.store, &mut copy, &id) {
                    self.set_problem(&id, &error);
                    return Err(error);
                }
                let mut visible = self.visible.write().unwrap();
                visible.snapshot = copy;
                visible.problems.remove(&id);
            } else {
                self.visible.write().unwrap().problems.remove(&id);
            }
        }
        Ok(self.status())
    }

    fn prospective_ready<'a>(
        &self,
        graph: &dependencies::Graph<'a>,
        order: &[&'a str],
        needed: &BTreeSet<&str>,
        candidates: &BTreeMap<String, Arc<Generation>>,
    ) -> BTreeSet<&'a str> {
        let visible = self.visible.read().unwrap();
        ready_ids(graph, order, |id| {
            let entry = if needed.contains(id) {
                candidates.get(id)
            } else {
                visible.current.get(id)
            };
            entry.is_some_and(|entry| entry.worker.is_alive())
        })
    }

    fn stopping(&self, id: &str) -> Vec<Arc<Generation>> {
        self.visible
            .read()
            .unwrap()
            .stopping
            .get(id)
            .into_iter()
            .flat_map(|entry| entry.values())
            .filter(|entry| !entry.worker.exited())
            .cloned()
            .collect()
    }

    async fn stop_interactive(self: &Arc<Self>, id: &str) -> Result<()> {
        let mut error = None;
        for entry in self.stopping(id) {
            let stopped = entry.worker.drain().await;
            if entry.worker.exited() {
                let _ = entry.view.dispose().await;
            } else if !entry.observing_exit.swap(true, Ordering::Relaxed) {
                let runtime = self.clone();
                let id = id.to_owned();
                let entry = entry.clone();
                tokio::spawn(async move {
                    // 只观察自行退出，不把普通停机失败升级为强停。
                    if entry.worker.wait_for_exit().await.is_ok() {
                        runtime.dispose_bounded(&id, &entry).await;
                    }
                });
            }
            if let Err(failure) = stopped {
                error = Some(failure.context(format!("generation {}", entry.number)));
            }
        }
        if let Some(error) = error {
            return Err(error);
        }
        ensure!(
            self.stopping(id).is_empty(),
            "at least one Worker exit is unconfirmed"
        );
        self.visible.write().unwrap().prune_stopping();
        Ok(())
    }

    async fn dispose_bounded(&self, id: &str, generation: &Generation) {
        if let Err(error) = generation.view.dispose().await {
            self.log.warn(format!(
                "plugin={id} generation={} cleanup reported: {error}",
                generation.number
            ));
        }
        self.visible.write().unwrap().prune_stopping();
    }

    fn set_problem(&self, id: &str, error: &anyhow::Error) {
        self.visible
            .write()
            .unwrap()
            .problems
            .insert(id.to_owned(), format!("{error:#}"));
    }

    async fn force_stop(&self, id: &str, number: u64) -> Result<Status> {
        let entry = loop {
            // 先注册通知，再查已撤路由代次；不能卡在普通停机持有的写操作锁之后。
            let changed = self.routing_changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            {
                let visible = self.visible.read().unwrap();
                if let Some(entry) = visible.stopping_generation(id, number) {
                    break entry;
                }
                visible.check_current_generation(id, number)?;
            }
            let _serialization = tokio::select! {
                _ = &mut changed => continue,
                guard = self.mutation.lock() => guard,
            };
            let mut visible = self.visible.write().unwrap();
            if let Some(entry) = visible.stopping_generation(id, number) {
                break entry;
            }
            visible.check_current_generation(id, number)?;
            dependencies::reject_reverse(&dependencies::graph(&visible.snapshot), id, false)?;
            let mut next = visible.snapshot.clone();
            next.plugins
                .get_mut(id)
                .context("plugin is not installed")?
                .enabled = false;
            self.store.save(&next)?;
            visible.snapshot = next;
            let entry = visible
                .retire(id)
                .expect("target generation checked under routing lock");
            self.routing_changed.notify_waiters();
            break entry;
        };
        // 对已退役代次不阻断依赖方：它们使用的是新代次而非本次强停目标。
        match entry.worker.force_stop().await {
            Ok(_) => {
                let _ = entry.view.dispose().await;
            }
            Err(error) => {
                self.set_problem(id, &error);
                return Err(error);
            }
        }
        let mut visible = self.visible.write().unwrap();
        visible.prune_stopping();
        if visible
            .snapshot
            .plugins
            .get(id)
            .is_some_and(|item| !item.enabled)
        {
            visible.problems.remove(id);
        }
        Ok(visible.status())
    }

    pub async fn shutdown(&self) -> Result<()> {
        let _serialization = self.mutation.lock().await;
        let (order, stopping) = {
            let mut visible = self.visible.write().unwrap();
            visible.shutting_down = true;
            let (order, unresolved) =
                dependencies::topology(&dependencies::graph(&visible.snapshot));
            let order: Vec<String> = order
                .into_iter()
                .chain(unresolved)
                .rev()
                .map(str::to_owned)
                .collect();
            let ids: Vec<_> = visible.current.keys().cloned().collect();
            for id in ids {
                visible.retire(&id);
            }
            (order, visible.stopping.clone())
        };
        self.routing_changed.notify_waiters();
        // 优先按逆拓扑停机；Rutis 根随后清理所有剩余资源。
        for id in order {
            if let Some(entries) = stopping.get(&id) {
                for entry in entries.values() {
                    self.dispose_bounded(&id, entry).await;
                }
            }
        }
        self.root
            .shutdown()
            .await
            .map_err(|error| anyhow::anyhow!("{error}"))
    }
}

impl Visible {
    fn unique_stream_provider(&self, method: StreamMethod) -> Option<&Generation> {
        let mut providers = self.current.iter().filter(|(id, entry)| {
            entry.worker.streaming_methods.contains(&method) && self.is_ready(id)
        });
        let first = providers.next()?.1;
        providers.next().is_none().then_some(first.as_ref())
    }

    fn check_current_generation(&self, id: &str, number: u64) -> Result<()> {
        ensure!(
            self.current
                .get(id)
                .is_some_and(|entry| entry.number == number && !entry.worker.exited()),
            "plugin {id} does not own live Worker generation {number}"
        );
        Ok(())
    }

    fn stopping_generation(&self, id: &str, number: u64) -> Option<Arc<Generation>> {
        self.stopping
            .get(id)?
            .get(&number)
            .filter(|entry| !entry.worker.exited())
            .cloned()
    }

    fn retire(&mut self, id: &str) -> Option<Arc<Generation>> {
        let entry = self.current.remove(id)?;
        entry.worker.retire_streams();
        self.stopping
            .entry(id.to_owned())
            .or_default()
            .insert(entry.number, entry.clone());
        Some(entry)
    }

    fn prune_stopping(&mut self) {
        self.stopping.retain(|_, by_number| {
            by_number.retain(|_, entry| !entry.worker.exited());
            !by_number.is_empty()
        });
    }

    fn is_ready(&self, id: &str) -> bool {
        // 派发热路径只检查目标的依赖闭包；有效快照上的已启动节点均无环。
        let mut seen = BTreeSet::new();
        let mut stack = vec![id];
        while let Some(id) = stack.pop() {
            if !seen.insert(id) {
                continue;
            }
            let Some(item) = self.snapshot.plugins.get(id) else {
                return false;
            };
            if !item.enabled
                || item.uninstall_pending
                || !self
                    .current
                    .get(id)
                    .is_some_and(|entry| entry.worker.is_alive())
            {
                return false;
            }
            stack.extend(
                item.active
                    .manifest
                    .dependencies
                    .iter()
                    .map(|dependency| dependency.id.as_str()),
            );
        }
        true
    }

    fn ready_ids(&self) -> BTreeSet<String> {
        let graph = dependencies::graph(&self.snapshot);
        let (order, _) = dependencies::topology(&graph);
        ready_ids(&graph, &order, |id| {
            self.current
                .get(id)
                .is_some_and(|entry| entry.worker.is_alive())
        })
        .into_iter()
        .map(str::to_owned)
        .collect()
    }

    fn status(&self) -> Status {
        let ready_ids = self.ready_ids();
        let graph = dependencies::graph(&self.snapshot);
        Status {
            plugins: self
                .snapshot
                .plugins
                .iter()
                .map(|(id, item)| {
                    let current = self.current.get(id);
                    let ready = current.filter(|_| ready_ids.contains(id));
                    let stopping: Vec<_> = self
                        .stopping
                        .get(id)
                        .into_iter()
                        .flat_map(|entries| entries.values())
                        .filter(|entry| !entry.worker.exited())
                        .collect();
                    let mut stopping_generations: Vec<_> =
                        stopping.iter().map(|entry| entry.number).collect();
                    if let Some(entry) =
                        current.filter(|entry| !entry.worker.is_alive() && !entry.worker.exited())
                    {
                        stopping_generations.push(entry.number);
                        stopping_generations.sort_unstable();
                    }
                    let problem = self
                        .problems
                        .get(id)
                        .cloned()
                        .or_else(|| current.and_then(|entry| entry.worker.problem()))
                        .or_else(|| stopping.iter().find_map(|entry| entry.worker.problem()))
                        .or_else(|| {
                            (item.enabled && ready.is_none())
                                .then(|| {
                                    dependencies::require_ready(graph[id.as_str()], |dep| {
                                        ready_ids.contains(dep)
                                    })
                                    .err()
                                    .map(|err| err.to_string())
                                })
                                .flatten()
                        });
                    PluginStatus {
                        plugin_id: id.clone(),
                        plugin_version: item.active.manifest.version.clone(),
                        digest: item.active.digest.clone(),
                        generation: ready.map(|entry| entry.number),
                        worker_generation: current
                            .filter(|entry| !entry.worker.exited())
                            .map(|entry| entry.number),
                        ready: ready.is_some(),
                        custom_reload: ready.is_some_and(|entry| entry.worker.supports_reload()),
                        config_path: current.and_then(|entry| entry.worker.config_path.clone()),
                        actions: ready
                            .map(|entry| entry.worker.actions.as_ref().clone())
                            .unwrap_or_default(),
                        async_actions: ready
                            .map(|entry| entry.worker.async_actions.iter().cloned().collect())
                            .unwrap_or_default(),
                        cooperative_actions: ready
                            .map(|entry| entry.worker.cooperative_actions.iter().cloned().collect())
                            .unwrap_or_default(),
                        streaming_methods: ready
                            .map(|entry| entry.worker.streaming_methods.as_ref().clone())
                            .unwrap_or_default(),
                        manifest: item.active.manifest.clone(),
                        enabled: item.enabled,
                        stopping_generations,
                        uninstall_pending: item.uninstall_pending,
                        problem,
                    }
                })
                .collect(),
        }
    }
}

fn ready_ids<'a>(
    graph: &dependencies::Graph<'a>,
    order: &[&'a str],
    live: impl Fn(&str) -> bool,
) -> BTreeSet<&'a str> {
    let mut ready = BTreeSet::new();
    for &id in order {
        let item = graph[id];
        if item.enabled
            && !item.uninstall_pending
            && live(id)
            && dependencies::require_ready(item, |dep| ready.contains(dep)).is_ok()
        {
            ready.insert(id);
        }
    }
    ready
}

struct WorkerAdapter {
    binary: PathBuf,
    package: Package,
    number: u64,
    launch: Arc<StdMutex<Option<std::result::Result<Worker, String>>>>,
    log: Log,
    store: Store,
    tasks: WorkerTasks,
    private_config: bool,
    boot_id: String,
}

impl rutis::Plugin for WorkerAdapter {
    type Deps = ();

    fn name(&self) -> &str {
        &self.package.manifest.plugin_id
    }

    async fn apply(&self, ctx: &rutis::Ctx, (): ()) -> rutis::Result {
        let worker = match Worker::launch(
            &self.binary,
            &self.package,
            self.number,
            self.log.clone(),
            &self.store,
            self.tasks.clone(),
            &self.boot_id,
        )
        .await
        {
            Ok(worker) => worker,
            Err(error) => {
                let error = if self.private_config {
                    "按候选配置启动 Worker 未能就绪；请检查配置格式、字段和插件前置条件".to_owned()
                } else {
                    format!("{error:#}")
                };
                *self.launch.lock().unwrap() = Some(Err(error.clone()));
                return Err(rutis::Error::msg(error));
            }
        };
        let cleanup = worker.clone();
        let log = self.log.clone();
        let source = format!(
            "plugin={} generation={}",
            self.package.manifest.plugin_id, self.number
        );
        ctx.effect(move || async move {
            match cleanup.drain().await {
                Ok(StopOutcome::Graceful) => log.debug(format!("{source} graceful stop confirmed")),
                Ok(StopOutcome::Forced) => {
                    log.warn(format!("{source} explicit force stop confirmed"))
                }
                Ok(StopOutcome::Failed(error)) => return Err(rutis::Error::msg(error)),
                Err(error) => {
                    if !cleanup.exited() {
                        log.warn(format!(
                            "{source} bounded recovery after stop failure: {error:#}"
                        ));
                        cleanup.force_stop().await.map_err(|failure| {
                            rutis::Error::msg(format!(
                                "graceful stop: {error:#}; bounded recovery: {failure:#}"
                            ))
                        })?;
                    }
                    return Err(rutis::Error::msg(format!("{error:#}")));
                }
            }
            Ok(())
        })?;
        *self.launch.lock().unwrap() = Some(Ok(worker));
        Ok(())
    }
}

fn uninstall_target(change: &Change) -> Option<String> {
    match change {
        Change::Uninstall { id } => Some(id.clone()),
        _ => None,
    }
}

async fn prepare_owner_removal(
    store: &Store,
    old: &Snapshot,
    next: &Snapshot,
    uninstall: Option<&str>,
) -> Result<()> {
    if let Some(id) = uninstall {
        owners::retire(store, old, id).await?;
        owners::forget(store, id)?;
    }
    for id in old
        .plugins
        .keys()
        .filter(|id| !next.plugins.contains_key(*id))
    {
        owners::retire(store, old, id).await?;
        owners::forget(store, id)?;
    }
    Ok(())
}

pub async fn removal_preflight(store: &Store) -> Result<()> {
    owners::check(store, &store.load()?).await
}

pub async fn stop_owners(store: &Store, ids: &[String], check: bool) -> Result<()> {
    owners::stop(store, &store.load()?, ids, check).await
}

fn payload_change(change: &Change) -> bool {
    !matches!(
        change,
        Change::SetEnabled { .. } | Change::ForceStop { .. } | Change::Reload { .. }
    )
}

pub(crate) fn payload_write(state: &Path) -> Result<std::fs::File> {
    let lock = try_payload_lock(state)?;
    require_plugin_mode(state)?;
    Ok(lock)
}

pub async fn offline_change(lease: &crate::admin::OfflineLease, change: Change) -> Result<Status> {
    offline_change_inner(lease, change, false).await
}

pub(crate) async fn setup_change(
    lease: &crate::admin::OfflineLease,
    change: Change,
) -> Result<Status> {
    offline_change_inner(lease, change, true).await
}

async fn offline_change_inner(
    lease: &crate::admin::OfflineLease,
    change: Change,
    setup_verified: bool,
) -> Result<Status> {
    let store = Store::new(lease.state_directory());
    let _payload = if !payload_change(&change) {
        None
    } else if setup_verified {
        Some(try_payload_lock(store.state_directory())?)
    } else {
        Some(payload_write(store.state_directory())?)
    };
    if matches!(change, Change::Reload { .. }) {
        bail!("cannot reload while Agent is stopped");
    }
    let (change, staged) = if let Change::ApplyArchive { selection } = change {
        let staged = selection.stage(store.state_directory())?;
        staged.authorize(store.state_directory())?;
        (
            Change::ApplyAuthorized {
                packages: staged.sources(),
            },
            Some(staged),
        )
    } else {
        (change, None)
    };
    let old = store.load()?;
    let removed = uninstall_target(&change);
    let plan = plan::plan(&store, &old, change)?;
    let mut next = plan.next;
    prepare_owner_removal(&store, &old, &next, removed.as_deref()).await?;
    if old != next {
        if let Some(staged) = &staged {
            staged.authorize(store.state_directory())?;
        }
        store.save(&next)?;
    }
    if let Some(id) = plan.uninstall {
        #[cfg(windows)]
        if let Some(entry) = old.plugins.get(&id).filter(|entry| entry.uninstall_pending) {
            store.confirm_legacy_worker_exits(&id, entry)?;
        }
        #[cfg(target_os = "linux")]
        store.confirm_worker_exits(&id).with_context(|| {
            format!("plugin {id} is disabled, but its uninstall remains pending")
        })?;
        plan::complete_uninstall(&store, &mut next, &id)?;
    }
    Ok(offline_status(&next))
}

pub fn offline_status(snapshot: &Snapshot) -> Status {
    // 离线不是启动失败；仅显式呈现兼容性和未完成卸载。
    let mut shown = Visible {
        snapshot: snapshot.clone(),
        ..Visible::default()
    };
    for (id, item) in &snapshot.plugins {
        if let Err(error) = check_compatibility(&item.active.manifest) {
            shown.problems.insert(id.clone(), error.to_string());
        }
    }
    let mut status = shown.status();
    for entry in &mut status.plugins {
        entry.problem = shown.problems.get(&entry.plugin_id).cloned();
    }
    status
}
