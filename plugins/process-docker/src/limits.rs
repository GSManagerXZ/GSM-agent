//! Docker 限额的转换、能力检查和 Inspect 对账。
use crate::{
    engine::{HostLimits, ResourceCapabilities},
    model::Fault,
};
use gsm_plugin_sdk::resource::ResourceLimits;

const NANOS_PER_MILLICORE: i64 = 1_000_000;
// Docker 将 NanoCpus 转为 100 ms 的 CFS 周期；内核最小配额为 1 ms。
const MIN_CPU_MILLICORES: u32 = 10;
const ENGINE_CFS_PERIOD_US: i64 = 100_000;
const MIN_MEMORY_BYTES: u64 = 6 * 1024 * 1024;

impl HostLimits {
    pub(crate) fn requested(limits: &ResourceLimits) -> Result<Self, Fault> {
        limits.validate().map_err(Fault::invalid)?;
        if limits
            .cpu_millicores
            .is_some_and(|cpu| cpu < MIN_CPU_MILLICORES)
        {
            return Err(Fault::invalid(format!(
                "Docker CPU 限额至少为 {MIN_CPU_MILLICORES} 毫核，避免内核抬高配额"
            )));
        }
        let memory = limits
            .memory_bytes
            .map(|bytes| {
                let signed = i64::try_from(bytes)
                    .map_err(|_| Fault::invalid("Docker 内存限额超出 Engine 整数范围"))?;
                if bytes < MIN_MEMORY_BYTES {
                    return Err(Fault::invalid(format!(
                        "Docker 内存限额至少为 {MIN_MEMORY_BYTES} 字节"
                    )));
                }
                let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
                if page <= 0 {
                    return Err(Fault::unavailable(
                        "无法核对 Linux 内存页大小，未派发限额操作",
                    ));
                }
                let page = page as u64;
                // 非整页值可能被 cgroup 舍入；最大整页值还可能与 v1 的无限制哨兵重叠。
                if bytes % page != 0 || bytes >= (i64::MAX as u64 / page) * page {
                    return Err(Fault::invalid(format!(
                        "Docker 内存限额须按 {page} 字节的页大小对齐，且不能达到无限制哨兵"
                    )));
                }
                Ok(signed)
            })
            .transpose()?;
        let nano_cpus = limits
            .cpu_millicores
            .map(|n| {
                let nanos = i64::from(n) * NANOS_PER_MILLICORE;
                // Engine 先乘 CFS 周期再除纳秒，校验乘积避免把溢出的量传给 Engine。
                nanos
                    .checked_mul(ENGINE_CFS_PERIOD_US)
                    .map(|_| nanos)
                    .ok_or_else(|| Fault::invalid("Docker CPU 限额超出 Engine CFS 配额整数范围"))
            })
            .transpose()?;
        Ok(Self {
            nano_cpus,
            memory,
            pids_limit: limits.task_limit.map(i64::from),
        })
    }

    pub(crate) fn require_support(self, capabilities: ResourceCapabilities) -> Result<(), Fault> {
        if self.nano_cpus.is_some() && !(capabilities.cpu_period && capabilities.cpu_quota) {
            return Err(Fault::unavailable(
                "Docker Engine 未确认 CFS CPU 配额支持，不会启动容器",
            ));
        }
        if self.memory.is_some() && !capabilities.memory_limit {
            return Err(Fault::unavailable(
                "Docker Engine 未确认内存限额支持，不会启动容器",
            ));
        }
        if self.pids_limit.is_some() && !capabilities.pids_limit {
            return Err(Fault::unavailable(
                "Docker Engine 未确认任务数限额支持，不会启动容器",
            ));
        }
        Ok(())
    }

    pub(crate) fn verify(self, observed: Self) -> Result<(), Fault> {
        for (name, expected, actual) in [
            ("NanoCpus", self.nano_cpus, observed.nano_cpus),
            ("Memory", self.memory, observed.memory),
            ("PidsLimit", self.pids_limit, observed.pids_limit),
        ] {
            if let Some(expected) = expected
                && actual != Some(expected)
            {
                return Err(Fault::unavailable(format!(
                    "Docker Inspect 未确认请求的 {name} 限额（请求 {expected}，实际 {actual:?}），未派发启动"
                )));
            }
        }
        Ok(())
    }

    pub(crate) fn reported(self) -> ResourceLimits {
        ResourceLimits {
            cpu_millicores: self
                .nano_cpus
                .filter(|n| n % NANOS_PER_MILLICORE == 0)
                .and_then(|n| u32::try_from(n / NANOS_PER_MILLICORE).ok())
                .filter(|n| *n > 0),
            memory_bytes: self
                .memory
                .and_then(|n| u64::try_from(n).ok())
                .filter(|n| *n > 0),
            task_limit: self
                .pids_limit
                .and_then(|n| u32::try_from(n).ok())
                .filter(|n| *n > 0),
        }
    }
}

pub(crate) fn check_create_warnings(warnings: Option<&[String]>) -> Result<(), Fault> {
    let warnings = warnings.ok_or_else(|| {
        Fault::unavailable("Docker 创建回执缺少 Warnings，无法确认限额，未派发启动")
    })?;
    if warnings.is_empty() {
        return Ok(());
    }
    // Engine 的警告没有稳定的代码；有限额时不能靠关键字推断警告不影响限额。
    let detail: String = warnings
        .iter()
        .flat_map(|line| line.chars().chain([' ']))
        .take(512)
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .collect();
    Err(Fault::unavailable(format!(
        "Docker 创建回执有警告，无法确认限额，未派发启动：{}",
        detail.trim()
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_unrepresentable_values_but_keeps_exact_units_and_empty_config() {
        assert_eq!(
            HostLimits::requested(&ResourceLimits::default()).unwrap(),
            HostLimits::default()
        );
        for input in [
            ResourceLimits {
                cpu_millicores: Some(9),
                ..Default::default()
            },
            ResourceLimits {
                cpu_millicores: Some(u32::MAX),
                ..Default::default()
            },
            ResourceLimits {
                memory_bytes: Some(u64::MAX),
                ..Default::default()
            },
            ResourceLimits {
                memory_bytes: Some(MIN_MEMORY_BYTES + 1),
                ..Default::default()
            },
            ResourceLimits {
                task_limit: Some(0),
                ..Default::default()
            },
        ] {
            assert!(HostLimits::requested(&input).is_err());
        }
        let input = ResourceLimits {
            cpu_millicores: Some(125),
            memory_bytes: Some(8 * 1024 * 1024),
            task_limit: Some(25),
        };
        let host = HostLimits::requested(&input).unwrap();
        assert_eq!(
            host,
            HostLimits {
                nano_cpus: Some(125_000_000),
                memory: Some(8_388_608),
                pids_limit: Some(25)
            }
        );
        assert_eq!(host.reported(), input);
        let unbounded = HostLimits {
            nano_cpus: Some(0),
            memory: None,
            pids_limit: Some(-1),
        };
        assert!(unbounded.reported().is_empty());
    }

    #[test]
    fn unsupported_or_unconfirmed_limits_and_warnings_fail_closed() {
        let limits = HostLimits {
            nano_cpus: Some(10_000_000),
            memory: Some(8_388_608),
            pids_limit: Some(25),
        };
        let capabilities = ResourceCapabilities {
            cpu_set: true,
            cpu_period: true,
            cpu_quota: true,
            memory_limit: true,
            pids_limit: true,
        };
        assert!(limits.require_support(capabilities).is_ok());
        assert!(
            limits
                .require_support(ResourceCapabilities {
                    cpu_quota: false,
                    ..capabilities
                })
                .is_err()
        );
        assert!(
            limits
                .require_support(ResourceCapabilities {
                    memory_limit: false,
                    ..capabilities
                })
                .is_err()
        );
        assert!(
            limits
                .require_support(ResourceCapabilities {
                    pids_limit: false,
                    ..capabilities
                })
                .is_err()
        );
        assert!(
            HostLimits::default()
                .require_support(ResourceCapabilities::default())
                .is_ok()
        );
        assert!(limits.verify(limits).is_ok());
        assert!(
            limits
                .verify(HostLimits {
                    memory: Some(0),
                    ..limits
                })
                .is_err()
        );
        assert!(
            limits
                .verify(HostLimits {
                    pids_limit: None,
                    ..limits
                })
                .is_err()
        );
        assert!(check_create_warnings(Some(&[])).is_ok());
        assert!(check_create_warnings(None).is_err());
        assert!(check_create_warnings(Some(&["No memory limit support".into()])).is_err());
    }
}
