use crate::store::{Manifest, Package, Snapshot, Store, valid_identifier};
use crate::worker::{InvokeError, Worker};
use anyhow::{Context, Result, ensure};
use gsm_plugin_sdk::Object;
use gsm_runtime_log::Log;
use rutis::host::{CtxHost, FiberView};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{
    Arc, Mutex as StdMutex, RwLock,
    atomic::{AtomicU64, Ordering},
};
use std::time::Duration;
use tokio::sync::Mutex;
use tokio::task::JoinHandle;

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", tag = "operation")]
pub enum Change {
    Apply { packages: Vec<PathBuf> },
    Reload { id: String },
    Rollback { id: String },
    Uninstall { id: String },
    Restore { snapshot: Snapshot },
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PluginStatus {
    pub plugin_id: String,
    pub plugin_version: String,
    pub digest: String,
    pub generation: Option<u64>,
    pub ready: bool,
    pub actions: Vec<gsm_plugin_sdk::Action>,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Status {
    pub plugins: Vec<PluginStatus>,
}

struct Visible {
    snapshot: Snapshot,
    current: BTreeMap<String, Generation>,
}

struct Generation {
    number: u64,
    worker: Worker,
    view: FiberView,
}

type Retired = BTreeMap<String, Vec<JoinHandle<Result<()>>>>;

pub struct Runtime {
    visible: RwLock<Visible>,
    retired: Mutex<Retired>,
    store: Store,
    log: Log,
    root: rutis::Ctx,
    sequence: AtomicU64,
}

pub enum RouteError {
    Missing,
    Invoke(InvokeError),
}

impl Runtime {
    pub async fn open(state: &Path, log: Log) -> Result<Arc<Self>> {
        let store = Store::new(state);
        let snapshot = store.load()?;
        let sink_log = log.clone();
        let root = rutis::Ctx::root_with_sink(
            tokio::runtime::Handle::current(),
            Arc::new(move |err| sink_log.warn(format!("rutis: {err}"))),
        );
        let runtime = Arc::new(Self {
            visible: RwLock::new(Visible {
                snapshot: snapshot.clone(),
                current: BTreeMap::new(),
            }),
            retired: Mutex::new(BTreeMap::new()),
            store,
            log,
            root,
            sequence: AtomicU64::new(0),
        });
        for (id, item) in snapshot.plugins {
            match runtime.start(&item.active).await {
                Ok(generation) => {
                    runtime
                        .visible
                        .write()
                        .unwrap()
                        .current
                        .insert(id, generation);
                }
                Err(error) => runtime
                    .log
                    .error(format!("could not restore plugin={id}: {error:#}")),
            }
        }
        Ok(runtime)
    }

    async fn start(&self, package: &Package) -> Result<Generation> {
        let number = self.sequence.fetch_add(1, Ordering::Relaxed) + 1;
        let binary = self.store.verify(package)?;
        let ready = Arc::new(StdMutex::new(None));
        let view = self.root.plugin(WorkerAdapter {
            binary,
            manifest: package.manifest.clone(),
            number,
            ready: ready.clone(),
            log: self.log.clone(),
        });
        let checked = async {
            view.running(Duration::from_secs(8))
                .await
                .map_err(|error| anyhow::anyhow!("{error}"))?;
            let worker = ready
                .lock()
                .unwrap()
                .take()
                .context("Rutis adapter ready without a worker")?;
            ensure!(
                worker.is_alive(),
                "candidate worker exited after its handshake"
            );
            Ok::<_, anyhow::Error>(worker)
        }
        .await;
        match checked {
            Ok(worker) => {
                self.log.info(format!(
                    "plugin={} version={} generation={number} Rutis ready",
                    package.manifest.plugin_id, package.manifest.version
                ));
                Ok(Generation {
                    number,
                    worker,
                    view,
                })
            }
            Err(error) => {
                let _ = view.dispose().await;
                Err(error)
            }
        }
    }

    pub fn status(&self) -> Status {
        let shown = self.visible.read().unwrap();
        status(&shown.snapshot, &shown.current)
    }

    pub fn snapshot(&self) -> Snapshot {
        self.visible.read().unwrap().snapshot.clone()
    }

    pub async fn invoke(
        &self,
        plugin: &str,
        action: String,
        request_id: String,
        input: Object,
    ) -> Result<(String, u64, Object), RouteError> {
        let (version, generation, reply) = {
            // 在持有路由读锁时入队；换代后不会再分派到旧代次。
            let shown = self.visible.read().unwrap();
            let Some(item) = shown.snapshot.plugins.get(plugin) else {
                return Err(RouteError::Missing);
            };
            let Some(active) = shown.current.get(plugin) else {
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

    pub async fn change(&self, change: Change) -> Result<Status> {
        let mut retired = self.retired.lock().await;
        for jobs in retired.values_mut() {
            jobs.retain(|task| !task.is_finished());
        }
        let old = self.snapshot();
        let (next, forced, clear) = plan(&self.store, &old, change, |id| {
            self.visible
                .read()
                .unwrap()
                .current
                .get(id)
                .is_none_or(|entry| !entry.worker.is_alive())
        })?;
        let needed: Vec<_> = next
            .plugins
            .iter()
            .filter(|(id, item)| {
                forced.contains(*id)
                    || old
                        .plugins
                        .get(*id)
                        .is_none_or(|old| old.active != item.active)
            })
            .map(|(id, info)| (id.clone(), info.active.clone()))
            .collect();
        let mut candidates = BTreeMap::<String, Generation>::new();
        let result = async {
            for (id, package) in needed {
                candidates.insert(id, self.start(&package).await?);
            }
            ensure!(
                candidates
                    .values()
                    .all(|candidate| candidate.worker.is_alive()),
                "candidate exited before version switch"
            );
            if next != old {
                self.store.save(&next)?;
            }
            Ok::<_, anyhow::Error>(())
        }
        .await;
        if let Err(error) = result {
            for (_, candidate) in candidates {
                let _ = candidate.view.dispose().await;
            }
            return Err(error.context("candidate was not activated; previous routes retained"));
        }
        let replaced = {
            let mut visible = self.visible.write().unwrap();
            let ids: Vec<_> = visible
                .current
                .keys()
                .filter(|id| !next.plugins.contains_key(*id) || candidates.contains_key(*id))
                .cloned()
                .collect();
            let replaced: Vec<_> = ids
                .into_iter()
                .filter_map(|id| visible.current.remove(&id).map(|entry| (id, entry)))
                .collect();
            visible.current.append(&mut candidates);
            visible.snapshot = next;
            replaced
        };
        for (id, generation) in replaced {
            let cleanup_log = self.log.clone();
            let name = id.clone();
            retired
                .entry(id)
                .or_default()
                .push(tokio::spawn(async move {
                    let result = generation
                        .view
                        .dispose()
                        .await
                        .map_err(|error| anyhow::anyhow!("{error}"));
                    match &result {
                        Ok(()) => cleanup_log.info(format!(
                            "plugin={name} generation={} Rutis disposed",
                            generation.number
                        )),
                        Err(error) => cleanup_log.warn(format!(
                            "plugin={name} generation={} cleanup reported: {error}",
                            generation.number
                        )),
                    }
                    result
                }));
        }
        if let Some(id) = clear {
            if let Some(jobs) = retired.remove(&id) {
                for job in jobs {
                    let _ = job.await;
                }
            }
            self.store.clear_versions(&id).with_context(|| {
                format!("plugin {id} is no longer routed, but payload cleanup failed")
            })?;
        }
        Ok(self.status())
    }

    pub async fn shutdown(&self) -> Result<()> {
        let _serialization = self.retired.lock().await;
        self.root
            .shutdown()
            .await
            .map_err(|error| anyhow::anyhow!("{error}"))
    }
}

struct WorkerAdapter {
    binary: PathBuf,
    manifest: Manifest,
    number: u64,
    ready: Arc<StdMutex<Option<Worker>>>,
    log: Log,
}

impl rutis::Plugin for WorkerAdapter {
    type Deps = ();

    fn name(&self) -> &str {
        &self.manifest.plugin_id
    }

    async fn apply(&self, ctx: &rutis::Ctx, (): ()) -> rutis::Result {
        let worker = Worker::launch(&self.binary, &self.manifest, self.number, self.log.clone())
            .await
            .map_err(|error| rutis::Error::msg(format!("{error:#}")))?;
        let cleanup = worker.clone();
        ctx.effect(move || async move {
            cleanup
                .drain()
                .await
                .map_err(|error| rutis::Error::msg(format!("{error:#}")))
        })?;
        *self.ready.lock().unwrap() = Some(worker);
        Ok(())
    }
}

pub fn offline_change(store: &Store, change: Change) -> Result<Status> {
    ensure!(
        !matches!(change, Change::Reload { .. }),
        "cannot reload while Agent is stopped"
    );
    let old = store.load()?;
    let (next, _, clear) = plan(store, &old, change, |_| false)?;
    if old != next {
        store.save(&next)?;
    }
    if let Some(id) = clear {
        store.clear_versions(&id)?;
    }
    Ok(offline_status(&next))
}

pub fn offline_status(snapshot: &Snapshot) -> Status {
    status(snapshot, &BTreeMap::new())
}

fn status(snapshot: &Snapshot, current: &BTreeMap<String, Generation>) -> Status {
    Status {
        plugins: snapshot
            .plugins
            .iter()
            .map(|(id, item)| {
                let ready = current
                    .get(id)
                    .filter(|generation| generation.worker.is_alive());
                PluginStatus {
                    plugin_id: id.clone(),
                    plugin_version: item.active.manifest.version.clone(),
                    digest: item.active.digest.clone(),
                    generation: ready.map(|entry| entry.number),
                    ready: ready.is_some(),
                    actions: ready
                        .map(|entry| entry.worker.actions.as_ref().clone())
                        .unwrap_or_default(),
                }
            })
            .collect(),
    }
}

fn plan(
    store: &Store,
    old: &Snapshot,
    change: Change,
    needs_recovery: impl Fn(&str) -> bool,
) -> Result<(Snapshot, BTreeSet<String>, Option<String>)> {
    let mut next = old.clone();
    let mut forced = BTreeSet::new();
    let mut clear = None;
    match change {
        Change::Apply { packages } => {
            ensure!(
                !packages.is_empty() && packages.len() <= 64,
                "apply requires 1 to 64 package paths"
            );
            let mut touched = BTreeSet::new();
            for path in packages {
                let active = store
                    .stage(&path)
                    .with_context(|| format!("prepare {}", path.display()))?;
                let id = active.manifest.plugin_id.clone();
                ensure!(
                    touched.insert(id.clone()),
                    "package batch has duplicate plugin: {id}"
                );
                let prior = next.plugins.get(&id);
                if prior.is_some_and(|item| item.active == active) {
                    // 只恢复本次明确选中且已退出的 Worker，不触碰其他插件。
                    if needs_recovery(&id) {
                        forced.insert(id);
                    }
                    continue;
                }
                let previous = prior.map(|item| item.active.clone());
                next.plugins
                    .insert(id, crate::store::Installed { active, previous });
            }
        }
        Change::Reload { id } => {
            ensure!(
                old.plugins.contains_key(&id),
                "plugin is not installed: {id}"
            );
            forced.insert(id);
        }
        Change::Uninstall { id } => {
            ensure!(valid_identifier(&id), "invalid plugin identifier");
            next.plugins.remove(&id);
            clear = Some(id);
        }
        Change::Rollback { id } => {
            let entry = next
                .plugins
                .get_mut(&id)
                .context("plugin is not installed")?;
            let previous = entry
                .previous
                .take()
                .context("no previous plugin version")?;
            store.verify(&previous)?;
            entry.previous = Some(std::mem::replace(&mut entry.active, previous));
        }
        Change::Restore { snapshot } => {
            store.validate(&snapshot, true)?;
            next = snapshot;
        }
    }
    Ok((next, forced, clear))
}
