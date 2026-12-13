use crate::sample::Counters;
#[cfg(target_os = "linux")]
use crate::{
    hardware,
    sample::{Hardware, Reading},
};
use anyhow::{Context, Result, ensure};
use std::{fs, path::Path};

#[cfg(target_os = "linux")]
pub fn inventory() -> Hardware {
    Hardware {
        model: hardware::cpu_model(),
        modules: fs::read("/sys/firmware/dmi/tables/DMI")
            .context("读取 DMI 失败")
            .and_then(|bytes| hardware::modules(&bytes)),
    }
}

#[cfg(target_os = "linux")]
pub fn read() -> Reading {
    Reading {
        cpu: fs::read_to_string("/proc/stat")
            .context("读取 /proc/stat 失败")
            .and_then(|s| cpu(&s)),
        memory: fs::read_to_string("/proc/meminfo")
            .context("读取 /proc/meminfo 失败")
            .and_then(|s| memory(&s)),
        network: devices(Path::new("/sys/class/net"), network),
        disk: devices(Path::new("/sys/block"), disk),
    }
}

fn cpu(stat: &str) -> Result<Counters> {
    let mut cores = Counters::new();
    for line in stat.lines() {
        let mut fields = line.split_whitespace();
        let Some(id) = fields.next() else { continue };
        if id
            .strip_prefix("cpu")
            .is_none_or(|n| n.parse::<u32>().is_err())
        {
            continue;
        }
        // guest 和 guest_nice 已计入 user/nice，iowait 不算 CPU 执行时间。
        let mut times = [0u64; 8];
        for t in &mut times {
            *t = fields.next().context("CPU 时间字段缺失")?.parse()?;
        }
        let total = times
            .iter()
            .try_fold(0u64, |s, &t| s.checked_add(t))
            .context("CPU 时间溢出")?;
        ensure!(
            cores
                .insert(id.into(), (times[3] + times[4], total))
                .is_none(),
            "逻辑核标识重复"
        );
    }
    ensure!(!cores.is_empty(), "未取得逐核时间");
    Ok(cores)
}

fn memory(info: &str) -> Result<(u64, u64)> {
    let bytes = |key: &str| -> Result<u64> {
        let mut fields = info
            .lines()
            .find_map(|l| l.strip_prefix(key))
            .with_context(|| format!("缺少 {key}"))?
            .split_whitespace();
        let kib = fields.next().context("内存数值缺失")?.parse::<u64>()?;
        ensure!(fields.next() == Some("kB"), "内存计量单位无效");
        kib.checked_mul(1024).context("内存数值溢出")
    };
    Ok((bytes("MemTotal:")?, bytes("MemAvailable:")?))
}

type Device = (String, (u64, u64));

fn devices(root: &Path, read: fn(&Path) -> Result<Option<Device>>) -> Result<Counters> {
    let mut result = Counters::new();
    for entry in fs::read_dir(root)? {
        let path = entry?.path();
        // 只统计设备层。网桥、veth、bond、dm、md、loop 等虚拟层没有 device 链接。
        if !path.join("device").try_exists()? {
            continue;
        }
        if let Some((id, pair)) = read(&path)? {
            ensure!(result.insert(id, pair).is_none(), "设备标识重复");
        }
    }
    ensure!(!result.is_empty(), "没有可统计的底层设备");
    Ok(result)
}

fn number(path: &Path, name: &str) -> Result<u64> {
    fs::read_to_string(path.join(name))?
        .trim()
        .parse()
        .with_context(|| format!("{name} 计数无效"))
}

fn network(path: &Path) -> Result<Option<Device>> {
    if number(path, "type")? == 772 {
        return Ok(None);
    }
    let index = number(path, "ifindex")?;
    let rx = number(path, "statistics/rx_bytes")?;
    let tx = number(path, "statistics/tx_bytes")?;
    ensure!(number(path, "ifindex")? == index, "读取期间网卡发生变化");
    Ok(Some((index.to_string(), (rx, tx))))
}

fn disk(path: &Path) -> Result<Option<Device>> {
    // /sys/block 只列整盘。排除有下层设备的叠加盘，按内核 512 字节扇区换算。
    if path.join("partition").try_exists()?
        || fs::read_dir(path.join("slaves"))?
            .next()
            .transpose()?
            .is_some()
    {
        return Ok(None);
    }
    let identity = || -> Result<String> {
        let mut id = fs::read_to_string(path.join("dev"))?.trim().to_owned();
        if path.join("diskseq").try_exists()? {
            id.push_str(&format!(":{}", number(path, "diskseq")?));
        }
        Ok(id)
    };
    let id = identity()?;
    let stat = fs::read_to_string(path.join("stat"))?;
    ensure!(identity()? == id, "读取期间磁盘发生变化");
    let bytes = |i| -> Result<u64> {
        stat.split_whitespace()
            .nth(i)
            .context("磁盘统计缺少扇区数")?
            .parse::<u64>()?
            .checked_mul(512)
            .context("磁盘字节数溢出")
    };
    Ok(Some((id, (bytes(2)?, bytes(6)?))))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn proc_uses_available_memory_and_excludes_guest_ticks() -> Result<()> {
        let cores = cpu("cpu 1 2\ncpu0 20 0 5 50 10 2 3 10 8 7\ncpu12 1 0 0 0 0 0 0 0\nintr 2")?;
        assert_eq!(cores.len(), 2);
        assert_eq!(cores["cpu0"], (60, 100));
        assert!(cpu("cpu0 4 5").is_err());
        assert_eq!(
            memory("MemTotal: 20 kB\nMemFree: 2 kB\nMemAvailable: 6 kB")?,
            (20480, 6144)
        );
        assert!(memory("MemTotal: 20 kB\nMemFree: 2 kB").is_err());
        Ok(())
    }

    #[test]
    fn sysfs_selects_one_layer_and_tracks_device_identity() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let net = temp.path().join("net");
        fs::create_dir_all(net.join("bridge"))?;
        fs::create_dir_all(net.join("lo/device"))?;
        fs::write(net.join("lo/type"), "772")?;
        let nic = net.join("eth0");
        fs::create_dir_all(nic.join("device"))?;
        fs::create_dir(nic.join("statistics"))?;
        for (name, n) in [
            ("type", "1"),
            ("ifindex", "5"),
            ("statistics/rx_bytes", "10"),
            ("statistics/tx_bytes", "20"),
        ] {
            fs::write(nic.join(name), n)?;
        }
        assert_eq!(
            devices(&net, network)?,
            Counters::from([("5".into(), (10, 20))])
        );
        let block = temp.path().join("block");
        for name in ["sda", "sda1", "stacked"] {
            fs::create_dir_all(block.join(name).join("device"))?;
            fs::create_dir(block.join(name).join("slaves"))?;
        }
        fs::write(block.join("sda1/partition"), "1")?;
        fs::write(block.join("stacked/slaves/sda"), "")?;
        fs::write(block.join("sda/dev"), "8:0\n")?;
        fs::write(block.join("sda/diskseq"), "9")?;
        fs::write(block.join("sda/stat"), "1 2 3 4 5 6 7 8")?;
        assert_eq!(
            devices(&block, disk)?,
            Counters::from([("8:0:9".into(), (1536, 3584))])
        );
        fs::write(block.join("sda/stat"), "1 2 3")?;
        assert!(devices(&block, disk).is_err());
        Ok(())
    }
}
