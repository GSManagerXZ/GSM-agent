use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};

#[cfg(target_arch = "x86_64")]
pub fn cpu_model() -> Option<String> {
    use std::arch::x86_64::__cpuid;
    if __cpuid(0x80000000).eax < 0x80000004 {
        return None;
    }
    let mut bytes = Vec::with_capacity(48);
    for leaf in 0x80000002..=0x80000004 {
        let r = __cpuid(leaf);
        for word in [r.eax, r.ebx, r.ecx, r.edx] {
            bytes.extend(word.to_le_bytes());
        }
    }
    text(&bytes)
}

#[cfg(not(target_arch = "x86_64"))]
pub fn cpu_model() -> Option<String> {
    None
}

fn text(bytes: &[u8]) -> Option<String> {
    let name = std::str::from_utf8(bytes).ok()?.trim_matches(['\0', ' ']);
    if name.is_empty()
        || name.len() > 128
        || name.chars().any(char::is_control)
        || matches!(
            name.to_ascii_lowercase().as_str(),
            "unknown"
                | "none"
                | "not specified"
                | "n/a"
                | "default string"
                | "to be filled by o.e.m."
        )
    {
        return None;
    }
    Some(name.to_owned())
}

fn word(row: &[u8], offset: usize) -> Option<u16> {
    Some(u16::from_le_bytes(
        row.get(offset..offset + 2)?.try_into().ok()?,
    ))
}

fn extended(row: &[u8], offset: usize) -> Option<u32> {
    let value = u32::from_le_bytes(row.get(offset..offset + 4)?.try_into().ok()?);
    (value > 0 && value <= i32::MAX as u32).then_some(value)
}

fn speed(row: &[u8], offset: usize, ext: usize) -> Option<u32> {
    match word(row, offset)? {
        0 => None,
        0xffff => extended(row, ext),
        n => Some(n.into()),
    }
}

// 仅投影 SMBIOS Type 17 的规格字段；不透传固件记录、序列号或资产标签。
pub fn modules(mut table: &[u8]) -> Result<Vec<Value>> {
    let mut result = Vec::new();
    while !table.is_empty() && table[0] != 127 {
        let len = usize::from(*table.get(1).context("固件记录缺少长度")?);
        ensure!((4..=table.len()).contains(&len), "固件记录长度无效");
        let (row, tail) = table.split_at(len);
        let end = tail
            .windows(2)
            .position(|b| b == [0, 0])
            .context("固件字符串表未结束")?;
        table = &tail[end + 2..];
        if row[0] != 17 {
            continue;
        }
        let size = match word(row, 0x0c).context("内存条记录不完整")? {
            0 => continue,
            0xffff => None,
            0x7fff => extended(row, 0x1c).map(|v| u64::from(v) << 20),
            n if n & 0x8000 != 0 => Some(u64::from(n & 0x7fff) << 10),
            n => Some(u64::from(n) << 20),
        };
        let part = row
            .get(0x1a)
            .filter(|&&index| index != row[0x18] && index != row[0x19])
            .and_then(|index| index.checked_sub(1))
            .and_then(|i| tail[..end].split(|&b| b == 0).nth(usize::from(i)))
            .and_then(text);
        let kind = match row.get(0x12) {
            Some(0x12) => Some("DDR"),
            Some(0x13) => Some("DDR2"),
            Some(0x18) => Some("DDR3"),
            Some(0x1a) => Some("DDR4"),
            Some(0x1b) => Some("LPDDR"),
            Some(0x1c) => Some("LPDDR2"),
            Some(0x1d) => Some("LPDDR3"),
            Some(0x1e) => Some("LPDDR4"),
            Some(0x22) => Some("DDR5"),
            Some(0x23) => Some("LPDDR5"),
            _ => None,
        };
        ensure!(result.len() < 4096, "内存条记录数量超出快照容量");
        result.push(json!({"partNumber":part, "capacityBytes":size.map(|n| n.to_string()),
            "type":kind, "speedMTs":speed(row, 0x15, 0x54), "configuredSpeedMTs":speed(row, 0x20, 0x58)}));
    }
    ensure!(!result.is_empty(), "固件未提供已安装的内存条信息");
    Ok(result)
}
