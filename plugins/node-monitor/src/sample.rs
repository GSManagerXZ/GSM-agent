use anyhow::Result;
use serde_json::{Value, json};
use std::{collections::BTreeMap, time::Duration};

// CPU 为 (空闲时间, 总时间)，网卡和磁盘为两个方向的累计字节。
pub type Counters = BTreeMap<String, (u64, u64)>;

pub struct Reading {
    pub cpu: Result<Counters>,
    pub memory: Result<(u64, u64)>,
    pub network: Result<Counters>,
    pub disk: Result<Counters>,
}

pub struct Hardware {
    pub model: Option<String>,
    pub modules: Result<Vec<Value>>,
}

fn delta(old: (u64, u64), new: (u64, u64)) -> Option<(u64, u64)> {
    Some((new.0.checked_sub(old.0)?, new.1.checked_sub(old.1)?))
}

// 必须先逐设备核对，再求和；另一块盘的增长可能掩盖某块盘的重置。
fn rates(old: Option<&Counters>, new: Option<&Counters>, elapsed: Duration) -> Option<[String; 2]> {
    let (old, new) = (old?, new?);
    if elapsed.is_zero() || new.is_empty() || old.keys().ne(new.keys()) {
        return None;
    }
    let mut bytes = [0u128; 2];
    for (id, &pair) in new {
        let (a, b) = delta(old[id], pair)?;
        bytes[0] += u128::from(a);
        bytes[1] += u128::from(b);
    }
    Some(
        bytes.map(|n| {
            ((n * 1_000_000_000 + elapsed.as_nanos() / 2) / elapsed.as_nanos()).to_string()
        }),
    )
}

fn percent((idle, total): (u64, u64)) -> Option<f64> {
    (total > 0 && idle <= total).then(|| (total - idle) as f64 * 100.0 / total as f64)
}

fn cpu(old: Option<&Counters>, new: Option<&Counters>) -> (Option<f64>, Vec<Value>) {
    let Some(new) = new else {
        return (None, vec![]);
    };
    let mut sum = old
        .filter(|o| o.keys().eq(new.keys()))
        .map(|_| (0u64, 0u64));
    let mut cores = Vec::with_capacity(new.len());
    for (id, &pair) in new {
        let change = old.and_then(|o| delta(*o.get(id)?, pair));
        let usage = change.and_then(percent);
        sum = sum.and_then(|(idle, total)| {
            usage?;
            let (a, b) = change?;
            Some((idle.checked_add(a)?, total.checked_add(b)?))
        });
        cores.push(json!({"id":id, "usagePercent":usage}));
    }
    (sum.and_then(percent), cores)
}

fn available<'a, T>(name: &str, value: &'a Result<T>, issues: &mut Vec<String>) -> Option<&'a T> {
    match value {
        Ok(v) => Some(v),
        Err(e) => {
            issues.push(format!("{name}不可用：{e:#}"));
            None
        }
    }
}

pub fn snapshot(
    hw: &Hardware,
    previous: Option<&Reading>,
    current: &Reading,
    elapsed: Duration,
) -> Value {
    let mut issues = Vec::new();
    let (usage, cores) = cpu(
        previous.and_then(|p| p.cpu.as_ref().ok()),
        available("CPU 计数", &current.cpu, &mut issues),
    );
    let memory = available("物理内存", &current.memory, &mut issues)
        .copied()
        .filter(|&(total, free)| {
            if total == 0 || free > total {
                issues.push("物理内存计数不一致".into());
                return false;
            }
            true
        });
    let modules = available("内存条规格", &hw.modules, &mut issues);
    let net = rates(
        previous.and_then(|p| p.network.as_ref().ok()),
        available("网络计数", &current.network, &mut issues),
        elapsed,
    );
    let disk = rates(
        previous.and_then(|p| p.disk.as_ref().ok()),
        available("磁盘计数", &current.disk, &mut issues),
        elapsed,
    );
    json!({
        "cpu": {"model":hw.model, "usagePercent":usage, "cores":cores},
        "memory": {
            "totalBytes":memory.map(|m| m.0.to_string()),
            "availableBytes":memory.map(|m| m.1.to_string()),
            "usedBytes":memory.map(|m| (m.0 - m.1).to_string()),
            "modules":modules,
        },
        "network": {"receiveBytesPerSecond":net.as_ref().map(|n| &n[0]), "sendBytesPerSecond":net.as_ref().map(|n| &n[1])},
        "disk": {"readBytesPerSecond":disk.as_ref().map(|n| &n[0]), "writeBytesPerSecond":disk.as_ref().map(|n| &n[1])},
        "issues":issues,
    })
}
