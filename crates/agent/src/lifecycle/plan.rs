use super::{Change, dependencies as deps};
use crate::store::{
    Installed, Manifest, Package, Snapshot, Store, check_compatibility, valid_identifier,
};
use anyhow::{Context, Result, bail, ensure};
use std::collections::BTreeSet;
use std::path::PathBuf;

pub(super) struct Plan {
    pub next: Snapshot,
    pub restart: BTreeSet<String>,
    pub recover: BTreeSet<String>,
    pub interactive_stop: Option<String>,
    pub uninstall: Option<String>,
}

pub(super) fn check_candidate(snapshot: &Snapshot, manifest: &Manifest) -> Result<bool> {
    check_compatibility(manifest)?;
    let mut graph = deps::graph(snapshot);
    let enabled = overlay(&mut graph, manifest)?;
    deps::validate(&graph)?;
    Ok(enabled)
}

fn overlay<'a>(graph: &mut deps::Graph<'a>, manifest: &'a Manifest) -> Result<bool> {
    let id = manifest.plugin_id.as_str();
    let prior = graph.get(id);
    ensure!(
        !prior.is_some_and(|item| item.uninstall_pending),
        "finish pending uninstall before installing {id}"
    );
    let enabled = prior.map_or_else(
        || manifest.default_enabled.unwrap_or(true),
        |prior| prior.enabled,
    );
    graph.insert(
        id,
        deps::Item {
            manifest,
            enabled,
            uninstall_pending: false,
        },
    );
    Ok(enabled)
}

pub fn preflight(store: &Store, snapshot: Snapshot, packages: &[PathBuf]) -> Result<()> {
    ensure!(
        packages.len() <= 64,
        "at most 64 package paths are supported"
    );
    // 快照可以来自目标框架尚未接管的状态；只读验证，不启动 Worker。
    store.validate(&snapshot, false)?;
    let manifests: Vec<_> = packages
        .iter()
        .map(|path| {
            store
                .inspect(path)
                .with_context(|| format!("inspect {}", path.display()))
        })
        .collect::<Result<_>>()?;
    let mut graph = deps::graph(&snapshot);
    let mut touched = BTreeSet::new();
    for manifest in &manifests {
        ensure!(
            touched.insert(manifest.plugin_id.as_str()),
            "package batch has duplicate plugin: {}",
            manifest.plugin_id
        );
        check_compatibility(manifest).with_context(|| format!("plugin {}", manifest.plugin_id))?;
        overlay(&mut graph, manifest)?;
    }
    deps::validate(&graph)?;
    let incompatibilities: Vec<_> = graph
        .values()
        .filter(|item| item.enabled)
        .filter_map(|item| {
            check_compatibility(item.manifest)
                .err()
                .map(|error| (item.manifest.plugin_id.as_str(), error))
        })
        .collect();
    if let Some((id, error)) = incompatibilities.first() {
        let all = incompatibilities
            .iter()
            .map(|(id, error)| format!("{id}: {error}"))
            .collect::<Vec<_>>()
            .join("; ");
        return Err(anyhow::Error::new(error.clone()).context(format!(
            "enabled plugins incompatible with target Agent (first: {id}): {all}"
        )));
    }
    Ok(())
}

pub(super) fn plan(store: &Store, old: &Snapshot, change: Change) -> Result<Plan> {
    let mut plan = Plan {
        next: old.clone(),
        restart: BTreeSet::new(),
        recover: BTreeSet::new(),
        interactive_stop: None,
        uninstall: None,
    };
    let next = &mut plan.next;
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
                install(next, id.clone(), active)?;
                plan.recover.insert(id);
            }
        }
        Change::Reload { id } => {
            let entry = installed(next, &id)?;
            ensure!(
                !entry.uninstall_pending,
                "finish pending uninstall before reloading {id}"
            );
            check_compatibility(&entry.active.manifest)?;
            plan.restart.insert(id);
        }
        Change::SetEnabled { id, enabled } => {
            if !enabled {
                deps::reject_reverse(&deps::graph(old), &id, false)?;
                plan.interactive_stop = Some(id.clone());
            }
            let entry = installed(next, &id)?;
            if enabled {
                ensure!(
                    !entry.uninstall_pending,
                    "finish pending uninstall before enabling {id}"
                );
                check_compatibility(&entry.active.manifest)?;
                plan.recover.insert(id.clone());
            }
            entry.enabled = enabled;
        }
        Change::Uninstall { id } => {
            ensure!(valid_identifier(&id), "invalid plugin identifier");
            if let Some(entry) = next.plugins.get_mut(&id) {
                deps::reject_reverse(&deps::graph(old), &id, true)?;
                entry.enabled = false;
                entry.uninstall_pending = true;
                plan.interactive_stop = Some(id.clone());
                plan.uninstall = Some(id);
            }
        }
        Change::Rollback { id } => {
            let entry = installed(next, &id)?;
            ensure!(
                !entry.uninstall_pending,
                "finish pending uninstall before rolling back {id}"
            );
            let previous = entry
                .previous
                .take()
                .context("no previous plugin version")?;
            check_compatibility(&previous.manifest)?;
            store.verify(&previous)?;
            entry.previous = Some(std::mem::replace(&mut entry.active, previous));
        }
        Change::Restore { snapshot } => {
            store.validate(&snapshot, true)?;
            for (id, entry) in &snapshot.plugins {
                if entry.enabled {
                    check_compatibility(&entry.active.manifest)
                        .with_context(|| format!("restore {id}"))?;
                }
            }
            for (id, entry) in &old.plugins {
                // 事务恢复可恢复旧选择，但不能丢掉尚未确认完成的删除记录。
                if entry.uninstall_pending {
                    ensure!(
                        snapshot
                            .plugins
                            .get(id)
                            .is_some_and(|entry| entry.uninstall_pending),
                        "finish pending uninstall before restoring {id}"
                    );
                }
            }
            *next = snapshot;
        }
        Change::ForceStop { .. } => {
            bail!("force stop requires a running Agent and an owned Worker generation")
        }
    }
    deps::validate(&deps::graph(next))?;
    Ok(plan)
}

fn installed<'a>(snapshot: &'a mut Snapshot, id: &str) -> Result<&'a mut Installed> {
    snapshot
        .plugins
        .get_mut(id)
        .with_context(|| format!("plugin is not installed: {id}"))
}

fn install(snapshot: &mut Snapshot, id: String, active: Package) -> Result<()> {
    let prior = snapshot.plugins.get(&id);
    ensure!(
        !prior.is_some_and(|entry| entry.uninstall_pending),
        "finish pending uninstall before installing {id}"
    );
    if prior.is_some_and(|entry| entry.active == active) {
        return Ok(());
    }
    let enabled = prior.map_or_else(
        || active.manifest.default_enabled.unwrap_or(true),
        |entry| entry.enabled,
    );
    let previous = prior.map(|entry| entry.active.clone());
    snapshot.plugins.insert(
        id,
        Installed {
            active,
            previous,
            enabled,
            uninstall_pending: false,
        },
    );
    Ok(())
}

pub(super) fn complete_uninstall(store: &Store, snapshot: &mut Snapshot, id: &str) -> Result<()> {
    store
        .clear_versions(id)
        .with_context(|| format!("plugin {id} is disabled, but its uninstall remains pending"))?;
    snapshot.plugins.remove(id);
    store
        .save(snapshot)
        .with_context(|| format!("payload removed, but uninstall record for {id} remains pending"))
}
