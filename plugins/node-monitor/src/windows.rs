use crate::{
    hardware,
    sample::{Counters, Hardware, Reading},
};
use anyhow::{Context, Result, ensure};
use std::{
    io,
    ptr::{null, null_mut},
    slice,
};
use windows_sys::{
    Win32::{
        NetworkManagement::IpHelper::{
            FreeMibTable, GetIfTable2, IF_TYPE_SOFTWARE_LOOPBACK, MIB_IF_ROW2,
        },
        System::{
            Performance::*,
            SystemInformation::{
                GetSystemFirmwareTable, GlobalMemoryStatusEx, MEMORYSTATUSEX, RSMB,
            },
        },
    },
    core::w,
};

pub fn inventory() -> Hardware {
    Hardware {
        model: hardware::cpu_model(),
        modules: firmware().and_then(|bytes| hardware::modules(&bytes[8..])),
    }
}

fn firmware() -> Result<Vec<u8>> {
    // RawSMBIOSData 有 8 字节头，Length 是其后表的长度。
    let size = unsafe { GetSystemFirmwareTable(RSMB, 0, null_mut(), 0) };
    if size == 0 {
        return Err(io::Error::last_os_error().into());
    }
    ensure!((8..=16 * 1024 * 1024).contains(&size), "SMBIOS 表大小无效");
    let mut bytes = vec![0; size as usize];
    let got = unsafe { GetSystemFirmwareTable(RSMB, 0, bytes.as_mut_ptr(), size) };
    if got == 0 {
        return Err(io::Error::last_os_error().into());
    }
    ensure!(
        got == size && u32::from_le_bytes(bytes[4..8].try_into()?) == size - 8,
        "SMBIOS 长度不一致"
    );
    Ok(bytes)
}

fn memory() -> Result<(u64, u64)> {
    let mut m = MEMORYSTATUSEX {
        dwLength: size_of::<MEMORYSTATUSEX>() as u32,
        ..Default::default()
    };
    if unsafe { GlobalMemoryStatusEx(&mut m) } == 0 {
        return Err(io::Error::last_os_error().into());
    }
    Ok((m.ullTotalPhys, m.ullAvailPhys))
}

fn interfaces(rows: &[MIB_IF_ROW2]) -> Result<Counters> {
    let mut result = Counters::new();
    for row in rows {
        // HardwareInterface 是第 0 位。只取硬件层，不把隧道、网桥等上层再加一次。
        if row.Type == IF_TYPE_SOFTWARE_LOOPBACK
            || row.InterfaceAndOperStatusFlags._bitfield & 1 == 0
        {
            continue;
        }
        let id = unsafe { row.InterfaceLuid.Value }.to_string();
        ensure!(
            result.insert(id, (row.InOctets, row.OutOctets)).is_none(),
            "网卡标识重复"
        );
    }
    ensure!(!result.is_empty(), "未发现硬件网卡");
    Ok(result)
}

fn network() -> Result<Counters> {
    let mut table = null_mut();
    let status = unsafe { GetIfTable2(&mut table) };
    if status != 0 {
        return Err(io::Error::from_raw_os_error(status as i32).into());
    }
    ensure!(!table.is_null(), "网卡表为空");
    // IP Helper 分配 NumEntries 行，转换后立即释放，绝不向快照传递表指针。
    unsafe {
        let rows = slice::from_raw_parts(
            std::ptr::addr_of!((*table).Table).cast(),
            (*table).NumEntries as usize,
        );
        let result = interfaces(rows);
        FreeMibTable(table.cast());
        result
    }
}

struct Query(PDH_HQUERY);
impl Drop for Query {
    fn drop(&mut self) {
        unsafe {
            PdhCloseQuery(self.0);
        }
    }
}

fn check(status: u32) -> Result<()> {
    ensure!(status == 0, "性能计数器错误 0x{status:08x}");
    Ok(())
}

fn raw(path: *const u16, processor: bool) -> Result<Counters> {
    // 使用原始累计值而非 PDH 格式化速率；每轮重新枚举通配符，包含热插拔变化。
    let mut query = null_mut();
    check(unsafe { PdhOpenQueryW(null(), 0, &mut query) })?;
    let query = Query(query);
    let mut counter = null_mut();
    check(unsafe { PdhAddEnglishCounterW(query.0, path, 0, &mut counter) })?;
    check(unsafe { PdhCollectQueryData(query.0) })?;
    let (mut size, mut count) = (0, 0);
    let status = unsafe { PdhGetRawCounterArrayW(counter, &mut size, &mut count, null_mut()) };
    ensure!(
        status == PDH_MORE_DATA && (1..=16 * 1024 * 1024).contains(&size),
        "无法取得计数器数组大小（0x{status:08x}）"
    );
    // PDH 返回同一缓冲区内的定长项和 UTF-16 名称，需要 8 字节对齐。
    let mut buffer = vec![0u64; (size as usize).div_ceil(8)];
    let items = buffer.as_mut_ptr().cast::<PDH_RAW_COUNTER_ITEM_W>();
    check(unsafe { PdhGetRawCounterArrayW(counter, &mut size, &mut count, items) })?;
    ensure!(
        size as usize <= buffer.len() * 8
            && count as usize <= size as usize / size_of::<PDH_RAW_COUNTER_ITEM_W>(),
        "性能计数器数组越界"
    );
    let end = items as usize + size as usize;
    let mut values = Counters::new();
    for item in unsafe { slice::from_raw_parts(items, count as usize) } {
        let start = item.szName as usize;
        ensure!(
            start >= items as usize && start < end && start.is_multiple_of(2),
            "计数器名称地址无效"
        );
        let name = unsafe { slice::from_raw_parts(item.szName, (end - start) / 2) };
        let len = name
            .iter()
            .position(|&ch| ch == 0)
            .context("计数器名称未结束")?;
        let id = String::from_utf16(&name[..len])?;
        // Processor Information 的逐核名称是 NUMA 节点,核；不统计各级汇总项。
        if processor {
            if !id
                .split_once(',')
                .is_some_and(|(a, b)| a.parse::<u32>().is_ok() && b.parse::<u32>().is_ok())
            {
                continue;
            }
        } else if id
            .split_whitespace()
            .next()
            .is_none_or(|n| n.parse::<u32>().is_err())
        {
            continue;
        }
        let r = item.RawValue;
        ensure!(
            matches!(r.CStatus, PDH_CSTATUS_VALID_DATA | PDH_CSTATUS_NEW_DATA),
            "计数器数据不可用（0x{:08x}）",
            r.CStatus
        );
        // % Processor Time 是反向计时器：FirstValue 为空闲时间，SecondValue 为时间基准。
        let pair = (
            r.FirstValue.try_into()?,
            if processor {
                r.SecondValue.try_into()?
            } else {
                0
            },
        );
        ensure!(values.insert(id, pair).is_none(), "性能计数器实例重复");
    }
    ensure!(!values.is_empty(), "没有可用的性能计数器实例");
    Ok(values)
}

fn disks() -> Result<Counters> {
    let mut reads = raw(w!("\\PhysicalDisk(*)\\Disk Read Bytes/sec"), false)?;
    let writes = raw(w!("\\PhysicalDisk(*)\\Disk Write Bytes/sec"), false)?;
    ensure!(reads.keys().eq(writes.keys()), "读取期间物理盘发生变化");
    for (key, pair) in &mut reads {
        pair.1 = writes[key].0;
    }
    Ok(reads)
}

pub fn read() -> Reading {
    Reading {
        cpu: raw(w!("\\Processor Information(*)\\% Processor Time"), true),
        memory: memory(),
        network: network(),
        disk: disks(),
    }
}

#[test]
fn network_excludes_loopback_and_virtual_layers() -> Result<()> {
    let mut nic = MIB_IF_ROW2::default();
    nic.InterfaceAndOperStatusFlags._bitfield = 1;
    nic.InterfaceLuid.Value = 42;
    nic.InOctets = 9;
    nic.OutOctets = 17;
    let mut loopback = nic;
    loopback.Type = IF_TYPE_SOFTWARE_LOOPBACK;
    let bridge = MIB_IF_ROW2::default();
    assert!(interfaces(&[loopback, bridge]).is_err());
    assert_eq!(
        interfaces(&[loopback, bridge, nic])?,
        Counters::from([("42".into(), (9, 17))])
    );
    Ok(())
}
