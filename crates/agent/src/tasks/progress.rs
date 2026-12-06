use gsm_plugin_sdk::{TaskProgress, TaskSnapshot, TaskState};
use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::time::Instant;

const INTERVAL: Duration = Duration::from_millis(250);
type Key = (u64, String);

#[derive(Clone, Default)]
pub(crate) struct Progress(Arc<Mutex<BTreeMap<Key, Sample>>>);
#[derive(Default)]
struct Sample {
    visible: Option<TaskProgress>,
    latest: Option<TaskProgress>,
    published: Option<Instant>,
}

pub(crate) struct Owner {
    cache: Progress,
    key: Key,
}
impl Drop for Owner {
    fn drop(&mut self) {
        self.cache.0.lock().unwrap().remove(&self.key);
    }
}

impl Progress {
    pub(crate) fn track(&self, generation: u64, task_id: &str) -> Option<Owner> {
        let key = (generation, task_id.to_owned());
        let mut entries = self.0.lock().unwrap();
        // 仅已派发任务占一个槽；拒绝重复所有权，并在进程内再加硬上界。
        if entries.len() >= super::CONCURRENT_TASKS || entries.contains_key(&key) {
            return None;
        }
        entries.insert(key.clone(), Sample::default());
        Some(Owner {
            cache: self.clone(),
            key,
        })
    }
    pub(crate) fn report(&self, generation: u64, task_id: &str, progress: TaskProgress) {
        if task_id.len() > 128 || !progress.is_valid() {
            return;
        }
        if let Some(entry) = self
            .0
            .lock()
            .unwrap()
            .get_mut(&(generation, task_id.to_owned()))
        {
            entry.latest = Some(progress);
            entry.publish(Instant::now());
        }
    }
    pub(crate) fn get(&self, snapshot: &TaskSnapshot) -> Option<TaskProgress> {
        if snapshot.state != TaskState::Running {
            return None;
        }
        let mut entries = self.0.lock().unwrap();
        let entry = entries.get_mut(&(snapshot.generation?, snapshot.task_id.clone()))?;
        entry.publish(Instant::now());
        entry.visible.clone()
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn task_progress_requires_running_owner_coalesces_and_cleans_up() {
        let cache = Progress::default();
        let owner = cache.track(7, "task-1").unwrap();
        let mut snapshot = TaskSnapshot {
            task_id: "task-1".into(),
            plugin_id: "fixture".into(),
            action: "work".into(),
            request_id: "request".into(),
            state: TaskState::Running,
            created_at_ms: 0,
            updated_at_ms: 0,
            plugin_version: "1.0.0".into(),
            generation: Some(7),
            output: None,
            error: None,
            cancellation_requested: None,
        };
        let sample = |bytes_transferred| TaskProgress {
            phase: "download".into(),
            bytes_transferred,
            total_bytes: Some(10),
            bytes_per_second: None,
        };
        cache.report(8, "task-1", sample(1));
        cache.report(7, "other", sample(1));
        cache.report(7, "task-1", sample(20));
        assert!(cache.get(&snapshot).is_none());
        cache.report(7, "task-1", sample(2));
        cache.report(7, "task-1", sample(4));
        cache.report(7, "task-1", sample(6));
        assert_eq!(cache.get(&snapshot), Some(sample(2)));
        cache
            .0
            .lock()
            .unwrap()
            .values_mut()
            .next()
            .unwrap()
            .published = Some(Instant::now() - INTERVAL);
        assert_eq!(cache.get(&snapshot), Some(sample(6)));
        snapshot.state = TaskState::Succeeded;
        assert!(cache.get(&snapshot).is_none());
        snapshot.state = TaskState::Running;
        drop(owner);
        assert!(cache.get(&snapshot).is_none());
    }
}

impl Sample {
    fn publish(&mut self, now: Instant) {
        if self.latest.is_some()
            && self
                .published
                .is_none_or(|last| now.duration_since(last) >= INTERVAL)
        {
            self.visible = self.latest.take();
            self.published = Some(now);
        }
    }
}
