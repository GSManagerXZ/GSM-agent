use super::{check, owned, raw};
use anyhow::{Context, Result, ensure};
use gsm_plugin_sdk::resource::{ResourceLimits, ResourceSample};
use std::{
    mem::{offset_of, size_of},
    path::Path,
    ptr::{null, null_mut},
};
use windows_sys::Win32::{
    Foundation::{HANDLE, WAIT_TIMEOUT},
    System::{
        JobObjects::*,
        ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS_EX},
        SystemInformation::{GetSystemInfo, SYSTEM_INFO},
        Threading::{
            ALL_PROCESSOR_GROUPS, GetActiveProcessorCount, OpenProcess,
            PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE, WaitForSingleObject,
        },
    },
};

pub struct Resources;

impl Resources {
    pub fn new(_state: &Path, _official: bool) -> Self {
        Self
    }

    pub fn verify_limits(&self, limits: &ResourceLimits) -> Result<()> {
        let job = owned(unsafe { CreateJobObjectW(null(), null()) })
            .context("无法探测 Windows Job 限额")?;
        self.configure(raw(&job), limits, None)
    }

    pub fn configure(
        &self,
        job: HANDLE,
        limits: &ResourceLimits,
        affinity: Option<usize>,
    ) -> Result<()> {
        limits.validate().map_err(anyhow::Error::msg)?;
        let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        let basic = &mut info.BasicLimitInformation;
        basic.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        if let Some(mask) = affinity {
            basic.LimitFlags |= JOB_OBJECT_LIMIT_AFFINITY;
            basic.Affinity = mask;
        }
        if let Some(tasks) = limits.task_limit {
            basic.LimitFlags |= JOB_OBJECT_LIMIT_ACTIVE_PROCESS;
            basic.ActiveProcessLimit = tasks;
        }
        if let Some(memory) = limits.memory_bytes {
            let mut system = SYSTEM_INFO::default();
            unsafe { GetSystemInfo(&mut system) };
            ensure!(
                system.dwPageSize != 0 && memory.is_multiple_of(u64::from(system.dwPageSize)),
                "Windows Job 提交内存上限须按 {} 字节页对齐",
                system.dwPageSize
            );
            info.JobMemoryLimit =
                usize::try_from(memory).context("Windows Job 提交内存超出宿主表示范围")?;
            basic.LimitFlags |= JOB_OBJECT_LIMIT_JOB_MEMORY;
        }
        set(
            job,
            JobObjectExtendedLimitInformation,
            &info,
            "无法设置 Windows Job CPU 绑定、进程数或提交内存上限",
        )?;
        let applied: JOBOBJECT_EXTENDED_LIMIT_INFORMATION =
            query(job, JobObjectExtendedLimitInformation)?;
        ensure!(
            applied.BasicLimitInformation.LimitFlags & info.BasicLimitInformation.LimitFlags
                == info.BasicLimitInformation.LimitFlags
                && affinity.is_none_or(|mask| applied.BasicLimitInformation.Affinity == mask)
                && limits
                    .task_limit
                    .is_none_or(|count| applied.BasicLimitInformation.ActiveProcessLimit == count)
                && limits
                    .memory_bytes
                    .is_none_or(|_| applied.JobMemoryLimit == info.JobMemoryLimit),
            "Windows Job 没有确认所请求的进程树限额"
        );
        if let Some(cpu) = limits.cpu_millicores {
            let rate = hard_rate(cpu, unsafe {
                GetActiveProcessorCount(ALL_PROCESSOR_GROUPS)
            })?;
            let info = JOBOBJECT_CPU_RATE_CONTROL_INFORMATION {
                ControlFlags: JOB_OBJECT_CPU_RATE_CONTROL_ENABLE
                    | JOB_OBJECT_CPU_RATE_CONTROL_HARD_CAP,
                Anonymous: JOBOBJECT_CPU_RATE_CONTROL_INFORMATION_0 { CpuRate: rate },
            };
            set(
                job,
                JobObjectCpuRateControlInformation,
                &info,
                "无法启用 Windows Job CPU 硬上限",
            )?;
            let applied: JOBOBJECT_CPU_RATE_CONTROL_INFORMATION =
                query(job, JobObjectCpuRateControlInformation)?;
            ensure!(
                applied.ControlFlags == info.ControlFlags
                    && unsafe { applied.Anonymous.CpuRate } == rate,
                "Windows Job 没有确认 CPU 硬上限"
            );
        }
        Ok(())
    }
}

fn hard_rate(millicores: u32, processors: u32) -> Result<u32> {
    ensure!(processors != 0, "无法确认 Windows 活动逻辑处理器数");
    ensure!(
        u64::from(millicores) <= 1000 * u64::from(processors),
        "CPU 上限超过 Windows 宿主逻辑处理器总容量"
    );
    // Job 以整机万分比表示硬上限。向下取整使实际上限不会超过要求；0 不能发送给系统。
    let rate = u64::from(millicores) * 10 / u64::from(processors);
    ensure!(rate > 0, "CPU 上限低于此 Windows 宿主可表示的最小硬上限");
    Ok(rate as u32)
}

fn set<T>(job: HANDLE, class: JOBOBJECTINFOCLASS, info: &T, message: &'static str) -> Result<()> {
    check(
        unsafe {
            SetInformationJobObject(job, class, (info as *const T).cast(), size_of::<T>() as u32)
        },
        message,
    )
}

fn query<T: Default>(job: HANDLE, class: JOBOBJECTINFOCLASS) -> Result<T> {
    let mut info = T::default();
    check(
        unsafe {
            QueryInformationJobObject(
                job,
                class,
                (&raw mut info).cast(),
                size_of::<T>() as u32,
                null_mut(),
            )
        },
        "无法查询 Windows Job 信息",
    )?;
    Ok(info)
}

pub(super) fn accounting(job: HANDLE) -> Result<JOBOBJECT_BASIC_ACCOUNTING_INFORMATION> {
    query(job, JobObjectBasicAccountingInformation)
}

pub(super) fn sample(job: HANDLE) -> Result<(Option<u64>, ResourceSample)> {
    let info = accounting(job)?;
    let cpu = u64::try_from(info.TotalUserTime).ok().and_then(|user| {
        user.checked_add(u64::try_from(info.TotalKernelTime).ok()?)?
            .checked_mul(100)
    });
    let memory = if info.ActiveProcesses == 0 {
        Some(0)
    } else {
        member_commit(job, info.ActiveProcesses)
    };
    Ok((
        cpu,
        ResourceSample {
            task_count: Some(u64::from(info.ActiveProcesses)),
            task_kind: Some("windows_job_active_processes".into()),
            memory_bytes: memory,
            memory_kind: memory.map(|_| "windows_job_member_private_commit".into()),
            ..ResourceSample::default()
        },
    ))
}

fn member_commit(job: HANDLE, count: u32) -> Option<u64> {
    let pids = process_ids(job, count)?;
    let mut total = 0u64;
    let mut handles = Vec::with_capacity(pids.len());
    for &pid in &pids {
        let process = owned(unsafe {
            OpenProcess(
                PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
                0,
                pid.try_into().ok()?,
            )
        })
        .ok()?;
        if !live_member(job, raw(&process)) {
            return None;
        }
        let mut counters = PROCESS_MEMORY_COUNTERS_EX {
            cb: size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32,
            ..Default::default()
        };
        if unsafe {
            K32GetProcessMemoryInfo(raw(&process), (&raw mut counters).cast(), counters.cb)
        } == 0
        {
            return None;
        }
        total = total.checked_add(counters.PrivateUsage as u64)?;
        handles.push(process);
    }
    // 保留进程句柄并再次核对名单；若采样期间成员变化或不可读取，宁缺省也不返回小计。
    if process_ids(job, count)? != pids
        || !handles.iter().all(|process| live_member(job, raw(process)))
    {
        return None;
    }
    Some(total)
}

pub(super) fn live_member(job: HANDLE, process: HANDLE) -> bool {
    let mut member = 0;
    unsafe {
        IsProcessInJob(process, job, &mut member) != 0
            && member != 0
            && WaitForSingleObject(process, 0) == WAIT_TIMEOUT
    }
}

fn process_ids(job: HANDLE, count: u32) -> Option<Vec<usize>> {
    // 分配和遍历有界；异常巨大进程树仍提供 Job CPU/活动进程数，不伪报内存。
    const MAX_MEMBERS: u32 = 1024;
    if !(1..=MAX_MEMBERS).contains(&count) {
        return None;
    }
    let offset = offset_of!(JOBOBJECT_BASIC_PROCESS_ID_LIST, ProcessIdList);
    let bytes = offset + count as usize * size_of::<usize>();
    let mut storage = vec![0usize; bytes.div_ceil(size_of::<usize>())];
    if unsafe {
        QueryInformationJobObject(
            job,
            JobObjectBasicProcessIdList,
            storage.as_mut_ptr().cast(),
            bytes as u32,
            null_mut(),
        )
    } == 0
    {
        return None;
    }
    let info = unsafe { &*storage.as_ptr().cast::<JOBOBJECT_BASIC_PROCESS_ID_LIST>() };
    if info.NumberOfAssignedProcesses != count || info.NumberOfProcessIdsInList != count {
        return None;
    }
    let mut pids = storage.split_off(offset / size_of::<usize>());
    pids.sort_unstable();
    if pids[0] == 0 || pids.windows(2).any(|pair| pair[0] == pair[1]) {
        return None;
    }
    Some(pids)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kernel_readback_confirms_job_limits_before_any_child() {
        let resources = Resources::new(Path::new("."), false);
        assert!(
            resources
                .verify_limits(&ResourceLimits {
                    memory_bytes: Some(1),
                    ..Default::default()
                })
                .is_err()
        );
        resources
            .verify_limits(&ResourceLimits {
                cpu_millicores: Some(500),
                memory_bytes: Some(128 * 1024 * 1024),
                task_limit: Some(2),
            })
            .unwrap();
    }

    #[test]
    fn cpu_cores_job_mask_round_trips_before_any_child() {
        assert_eq!(super::super::affinity_mask(&[0, 2, 4]).unwrap(), 21);
        assert!(super::super::affinity_mask(&[64]).is_err());
        let job = owned(unsafe { CreateJobObjectW(null(), null()) }).unwrap();
        Resources
            .configure(raw(&job), &ResourceLimits::default(), Some(1))
            .unwrap();
    }

    #[test]
    fn cpu_rate_rejects_zero_and_over_host_and_rounds_down() {
        assert!(hard_rate(1, 64).is_err());
        assert!(hard_rate(1, 0).is_err());
        assert!(hard_rate(8001, 8).is_err());
        assert_eq!(hard_rate(1000, 24).unwrap(), 416);
        assert_eq!(hard_rate(8000, 8).unwrap(), 10_000);
    }
}
