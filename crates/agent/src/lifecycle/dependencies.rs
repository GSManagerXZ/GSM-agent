use crate::store::{Manifest, Snapshot};
use gsm_plugin_manifest::dependency_version_matches;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DependencyErrorKind {
    Missing,
    Disabled,
    VersionMismatch,
    Cycle,
    NotReady,
    InUse,
}

#[derive(Debug)]
pub struct DependencyError {
    pub plugin_id: String,
    pub dependency_id: String,
    pub kind: DependencyErrorKind,
    pub blockers: Vec<String>,
    pub version_conflict: Option<Box<VersionConflict>>,
    pub detail: String,
}

#[derive(Debug)]
pub struct VersionConflict {
    pub requirement: String,
    pub actual: String,
}

impl std::fmt::Display for DependencyError {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            out,
            "plugin {}: dependency {}: {:?} ({})",
            self.plugin_id, self.dependency_id, self.kind, self.detail
        )
    }
}

impl std::error::Error for DependencyError {}

impl DependencyError {
    fn new(
        plugin: &str,
        dependency: &str,
        kind: DependencyErrorKind,
        detail: impl Into<String>,
    ) -> Self {
        Self {
            plugin_id: plugin.into(),
            dependency_id: dependency.into(),
            kind,
            blockers: vec![],
            version_conflict: None,
            detail: detail.into(),
        }
    }
}

#[derive(Clone, Copy)]
pub(super) struct Item<'a> {
    pub manifest: &'a Manifest,
    pub enabled: bool,
    pub uninstall_pending: bool,
}

pub(super) type Graph<'a> = BTreeMap<&'a str, Item<'a>>;

pub(super) fn graph(snapshot: &Snapshot) -> Graph<'_> {
    snapshot
        .plugins
        .iter()
        .map(|(id, item)| {
            (
                id.as_str(),
                Item {
                    manifest: &item.active.manifest,
                    enabled: item.enabled,
                    uninstall_pending: item.uninstall_pending,
                },
            )
        })
        .collect()
}

pub(super) fn edges(graph: &Graph<'_>, item: Item<'_>) -> Result<(), DependencyError> {
    let plugin = &item.manifest.plugin_id;
    if item.uninstall_pending {
        return Ok(());
    }
    for dep in &item.manifest.dependencies {
        let Some(other) = graph
            .get(dep.id.as_str())
            .filter(|other| !other.uninstall_pending)
        else {
            return Err(DependencyError::new(
                plugin,
                &dep.id,
                DependencyErrorKind::Missing,
                "required plugin is not installed",
            ));
        };
        if let Some(requirement) = &dep.version_requirement
            && !dependency_version_matches(requirement, &other.manifest.version)
        {
            let mut error = DependencyError::new(
                plugin,
                &dep.id,
                DependencyErrorKind::VersionMismatch,
                format!(
                    "requires {requirement}, installed {}",
                    other.manifest.version
                ),
            );
            error.version_conflict = Some(Box::new(VersionConflict {
                requirement: requirement.clone(),
                actual: other.manifest.version.clone(),
            }));
            return Err(error);
        }
        if item.enabled && !other.enabled {
            return Err(DependencyError::new(
                plugin,
                &dep.id,
                DependencyErrorKind::Disabled,
                "required plugin is disabled",
            ));
        }
    }
    Ok(())
}

pub(super) fn topology<'a>(graph: &Graph<'a>) -> (Vec<&'a str>, BTreeSet<&'a str>) {
    // 迭代拓扑，避免长依赖链耗尽线程栈。缺失边由 edges 单独报告。
    let mut incoming: BTreeMap<_, usize> = graph.keys().map(|&id| (id, 0)).collect();
    let mut dependents: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for (&id, item) in graph {
        if item.uninstall_pending {
            continue;
        }
        for dep in &item.manifest.dependencies {
            if let Some((&dependency, other)) = graph.get_key_value(dep.id.as_str())
                && !other.uninstall_pending
            {
                *incoming.get_mut(id).expect("existing vertex") += 1;
                dependents.entry(dependency).or_default().push(id);
            }
        }
    }
    let mut ready: BTreeSet<_> = incoming
        .iter()
        .filter_map(|(&id, &n)| (n == 0).then_some(id))
        .collect();
    let mut order = Vec::with_capacity(graph.len());
    while let Some(id) = ready.pop_first() {
        incoming.remove(id);
        order.push(id);
        for &other in dependents.get(id).into_iter().flatten() {
            let left = incoming.get_mut(other).expect("unvisited dependent");
            *left -= 1;
            if *left == 0 {
                ready.insert(other);
            }
        }
    }
    (order, incoming.into_keys().collect())
}

pub(super) fn validate(graph: &Graph<'_>) -> anyhow::Result<()> {
    for item in graph.values() {
        edges(graph, *item)?;
    }
    let (_, remaining) = topology(graph);
    if let Some(&root) = remaining.first() {
        // 从剩余分量沿未解除的边找到真实环，而非把下游依赖方误标为环成员。
        let mut seen = BTreeSet::new();
        let mut current = root;
        loop {
            seen.insert(current);
            let dep = graph[current]
                .manifest
                .dependencies
                .iter()
                .find(|dep| remaining.contains(dep.id.as_str()))
                .expect("unresolved vertex has unresolved edges");
            if seen.contains(dep.id.as_str()) {
                return Err(DependencyError::new(
                    current,
                    &dep.id,
                    DependencyErrorKind::Cycle,
                    "required dependency cycle",
                )
                .into());
            }
            current = &dep.id;
        }
    }
    Ok(())
}

pub(super) fn require_ready(
    item: Item<'_>,
    mut ready: impl FnMut(&str) -> bool,
) -> Result<(), DependencyError> {
    for dep in &item.manifest.dependencies {
        if !ready(&dep.id) {
            return Err(DependencyError::new(
                &item.manifest.plugin_id,
                &dep.id,
                DependencyErrorKind::NotReady,
                "required plugin is not ready",
            ));
        }
    }
    Ok(())
}

pub(super) fn reject_reverse(graph: &Graph<'_>, id: &str, uninstall: bool) -> anyhow::Result<()> {
    let mut reverse: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for (&dependent, item) in graph {
        for dep in &item.manifest.dependencies {
            reverse.entry(&dep.id).or_default().push(dependent);
        }
    }
    let mut seen = BTreeSet::from([id]);
    let mut visiting = vec![id];
    let mut blockers = BTreeSet::new();
    while let Some(current) = visiting.pop() {
        for &dependent in reverse.get(current).into_iter().flatten() {
            if seen.insert(dependent) {
                visiting.push(dependent);
                if uninstall || graph[dependent].enabled {
                    blockers.insert(dependent.to_owned());
                }
            }
        }
    }
    let Some(first) = blockers.first() else {
        return Ok(());
    };
    let mut error = DependencyError::new(
        first,
        id,
        DependencyErrorKind::InUse,
        format!(
            "required by {}",
            blockers.iter().cloned().collect::<Vec<_>>().join(", ")
        ),
    );
    error.blockers = blockers.into_iter().collect();
    Err(error.into())
}
