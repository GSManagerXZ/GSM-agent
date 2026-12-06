use chrono::{DateTime, FixedOffset};
use gsm_plugin_sdk::resource::{ResourceLimits, ResourceSample};
use serde::Deserialize;
use std::collections::BTreeMap;

use super::{EngineError, Result};

#[derive(Debug, Deserialize)]
pub(crate) struct Stats {
    pub(crate) id: Option<String>,
    read: Option<String>,
    preread: Option<String>,
    cpu_stats: Option<CpuStats>,
    precpu_stats: Option<CpuStats>,
    memory_stats: Option<MemoryStats>,
    pids_stats: Option<PidsStats>,
    networks: Option<BTreeMap<String, NetworkStats>>,
    blkio_stats: Option<BlockStats>,
}

#[derive(Debug, Deserialize)]
struct CpuStats {
    cpu_usage: Option<CpuUsage>,
    system_cpu_usage: Option<u64>,
    online_cpus: Option<u32>,
}

#[derive(Debug, Deserialize)]
struct CpuUsage {
    total_usage: Option<u64>,
    percpu_usage: Option<Vec<u64>>,
}

#[derive(Debug, Deserialize)]
struct MemoryStats {
    usage: Option<u64>,
}

#[derive(Debug, Deserialize)]
struct PidsStats {
    current: Option<u64>,
}

#[derive(Debug, Deserialize)]
struct NetworkStats {
    rx_bytes: Option<u64>,
    tx_bytes: Option<u64>,
}

#[derive(Debug, Deserialize)]
struct BlockStats {
    io_service_bytes_recursive: Option<Vec<BlockEntry>>,
}

#[derive(Debug, Deserialize)]
struct BlockEntry {
    op: String,
    value: Option<u64>,
}

impl CpuStats {
    fn cpus(&self) -> Option<u32> {
        self.online_cpus.filter(|n| *n > 0).or_else(|| {
            u32::try_from(self.cpu_usage.as_ref()?.percpu_usage.as_ref()?.len())
                .ok()
                .filter(|n| *n > 0)
        })
    }

    fn percent(&self, before: &Self) -> Option<f64> {
        let cpus = self.cpus()?;
        if before.cpus().is_some_and(|n| n != cpus) {
            return None;
        }
        let container = self
            .cpu_usage
            .as_ref()?
            .total_usage?
            .checked_sub(before.cpu_usage.as_ref()?.total_usage?)?;
        let system = self
            .system_cpu_usage?
            .checked_sub(before.system_cpu_usage.filter(|n| *n > 0)?)?;
        (system > 0).then(|| container as f64 / system as f64 * f64::from(cpus) * 100.0)
    }
}

fn read_time(raw: Option<&str>) -> Option<DateTime<FixedOffset>> {
    DateTime::parse_from_rfc3339(raw?)
        .ok()
        .filter(|at| at.timestamp_millis() > 0)
}

impl Stats {
    pub(crate) fn sample(self, started_at: &str, limits: ResourceLimits) -> Result<ResourceSample> {
        let started_at = DateTime::parse_from_rfc3339(started_at)
            .map_err(|_| EngineError::Protocol("stats 的已绑定启动时间无效".into()))?;
        let at = read_time(self.read.as_deref())
            .filter(|at| *at >= started_at)
            .ok_or_else(|| {
                EngineError::Protocol("Engine 未报告当前运行代次内的 stats 采样时间".into())
            })?;
        let cpu_percent = read_time(self.preread.as_deref())
            .filter(|before| *before >= started_at && *before < at)
            .and_then(|_| {
                self.cpu_stats
                    .as_ref()?
                    .percent(self.precpu_stats.as_ref()?)
            });
        let memory_bytes = self.memory_stats.and_then(|stats| stats.usage);
        let task_count = self.pids_stats.and_then(|stats| stats.current);
        let network = |read: fn(&NetworkStats) -> Option<u64>| {
            let entries = self.networks.as_ref()?;
            if entries.is_empty() {
                return None;
            }
            entries
                .values()
                .try_fold(0u64, |sum, stats| sum.checked_add(read(stats)?))
        };
        let block = |direction: &str| {
            let mut entries = self
                .blkio_stats
                .as_ref()?
                .io_service_bytes_recursive
                .as_ref()?
                .iter()
                .filter(|entry| entry.op.eq_ignore_ascii_case(direction));
            let first = entries.next()?.value?;
            entries.try_fold(first, |sum, entry| sum.checked_add(entry.value?))
        };
        Ok(ResourceSample {
            sampled_at_unix_ms: at.timestamp_millis() as u64,
            cpu_percent,
            memory_bytes,
            memory_kind: memory_bytes.map(|_| "cgroup_usage".into()),
            task_count,
            task_kind: task_count.map(|_| "cgroup_tasks".into()),
            rx_bytes: network(|stats| stats.rx_bytes),
            tx_bytes: network(|stats| stats.tx_bytes),
            read_bytes: block("read"),
            write_bytes: block("write"),
            limits,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    const START: &str = "2026-12-06T12:00:00Z";

    fn sample(input: Value) -> ResourceSample {
        serde_json::from_value::<Stats>(input)
            .unwrap()
            .sample(START, ResourceLimits::default())
            .unwrap()
    }

    #[test]
    fn reports_engine_counters_and_cpu_with_a_verified_delta() {
        let mut data = json!({
            "read":"2026-12-06T12:00:01Z",
            "cpu_stats":{"cpu_usage":{"total_usage":50}, "system_cpu_usage":1000, "online_cpus":4},
            "memory_stats":{"usage":4096, "stats":{"cache":256}},
            "pids_stats":{"current":6},
            "networks":{"eth0":{"rx_bytes":2,"tx_bytes":5},"eth1":{"rx_bytes":3,"tx_bytes":7}},
            "blkio_stats":{"io_service_bytes_recursive":[{"op":"Read","value":12}, {"op":"read","value":3}, {"op":"Write","value":7}, {"op":"Total","value":99}]}
        });
        let first = sample(data.clone());
        data["preread"] = data["read"].clone();
        data["precpu_stats"] = data["cpu_stats"].clone();
        assert_eq!(first.cpu_percent, None);
        assert_eq!(
            (first.memory_bytes, first.task_count),
            (Some(4096), Some(6))
        );
        assert_eq!(
            (first.memory_kind.as_deref(), first.task_kind.as_deref()),
            (Some("cgroup_usage"), Some("cgroup_tasks"))
        );
        assert_eq!(
            (
                first.rx_bytes,
                first.tx_bytes,
                first.read_bytes,
                first.write_bytes
            ),
            (Some(5), Some(12), Some(15), Some(7))
        );
        data["read"] = json!("2026-12-06T12:00:02Z");
        data["cpu_stats"]["cpu_usage"]["total_usage"] = json!(100);
        data["cpu_stats"]["system_cpu_usage"] = json!(1100);
        assert_eq!(sample(data.clone()).cpu_percent, Some(200.0));
        data["cpu_stats"]["cpu_usage"]["total_usage"] = json!(50);
        assert_eq!(sample(data.clone()).cpu_percent, Some(0.0));
        data["preread"] = json!("2026-12-06T11:59:59Z");
        assert_eq!(sample(data.clone()).cpu_percent, None);
        data["preread"] = json!("2026-12-06T12:00:01Z");
        data["cpu_stats"]["cpu_usage"]["total_usage"] = json!(49);
        assert_eq!(sample(data).cpu_percent, None);
    }

    #[test]
    fn incomplete_and_overflowed_metrics_do_not_become_zero() {
        let sample = sample(json!({"read":START,"memory_stats":{},"pids_stats":null,
            "networks":{"eth0":{"rx_bytes":u64::MAX},"eth1":{"rx_bytes":1,"tx_bytes":0}},
            "blkio_stats":{"io_service_bytes_recursive":[{"op":"Read","value":0}]}}));
        assert_eq!(sample.cpu_percent, None);
        assert_eq!(
            (
                sample.memory_bytes,
                sample.memory_kind,
                sample.task_count,
                sample.task_kind
            ),
            (None, None, None, None)
        );
        assert_eq!(
            (
                sample.rx_bytes,
                sample.tx_bytes,
                sample.read_bytes,
                sample.write_bytes
            ),
            (None, None, Some(0), None)
        );
        for time in ["", "0001-01-01T00:00:00Z", "2026-12-06T11:59:59Z"] {
            let raw: Stats = serde_json::from_value(json!({"read":time})).unwrap();
            assert!(raw.sample(START, ResourceLimits::default()).is_err());
        }
    }
}
