use anyhow::{Context, Result};
use gsm_runtime_log::terminal;
use std::{
    collections::BTreeMap,
    fs::{self, File},
    io::{self, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    sync::{
        OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::Duration,
};

static INTERRUPTED: AtomicBool = AtomicBool::new(false);
static HANDLER: OnceLock<Result<(), ctrlc::Error>> = OnceLock::new();

pub fn install_handler() -> Result<()> {
    HANDLER
        .get_or_init(|| ctrlc::set_handler(|| INTERRUPTED.store(true, Ordering::Relaxed)))
        .as_ref()
        .map_err(|e| anyhow::anyhow!("无法安装 Ctrl+C 处理程序：{e}"))?;
    Ok(())
}

pub fn follow(directory: &Path) -> Result<()> {
    follow_many(&[directory])
}

pub fn follow_many(directories: &[&Path]) -> Result<()> {
    println!("\n实时日志（Ctrl+C 返回菜单；不会停止进程）");
    for directory in directories {
        println!("  {}", directory.display());
    }
    let mut offsets = vec![BTreeMap::new(); directories.len()];
    let mut initial = true;
    while !INTERRUPTED.swap(false, Ordering::Relaxed) {
        terminal::with_stdout(|output, color| {
            poll_many(directories, &mut offsets, initial, output, color)
        })?;
        initial = false;
        thread::sleep(Duration::from_millis(200));
    }
    Ok(())
}

fn poll_many(
    directories: &[&Path],
    offsets: &mut [BTreeMap<PathBuf, u64>],
    initial: bool,
    output: &mut dyn Write,
    color: bool,
) -> Result<()> {
    for (directory, offsets) in directories.iter().zip(offsets) {
        poll(directory, offsets, initial, output, color)?;
    }
    Ok(())
}

fn poll(
    directory: &Path,
    offsets: &mut BTreeMap<PathBuf, u64>,
    initial: bool,
    output: &mut dyn Write,
    color: bool,
) -> Result<()> {
    let items = match fs::read_dir(directory) {
        Ok(items) => items,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error).context("无法列出日志目录"),
    };
    let mut paths = Vec::new();
    for item in items {
        let item = item?;
        let path = item.path();
        if path.extension().is_some_and(|ext| ext == "log") && item.file_type()?.is_file() {
            paths.push(path);
        }
    }
    paths.sort_unstable();
    offsets.retain(|path, _| paths.binary_search(path).is_ok());
    for path in paths {
        let mut file = match File::open(&path) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => {
                return Err(error).with_context(|| format!("无法读日志 {}", path.display()));
            }
        };
        let len = file.metadata()?.len();
        let start = offsets.entry(path).or_insert_with(|| {
            if initial {
                len.saturating_sub(8 * 1024)
            } else {
                0
            }
        });
        if *start > len {
            *start = 0;
        }
        if len == *start {
            continue;
        }
        file.seek(SeekFrom::Start(*start))?;
        let mut bytes = Vec::new();
        file.take(128 * 1024).read_to_end(&mut bytes)?;
        if let Some(last) = bytes.iter().rposition(|b| *b == b'\n') {
            let skip = if initial && *start > 0 {
                bytes.iter().position(|b| *b == b'\n').unwrap_or(last) + 1
            } else {
                0
            };
            if skip <= last {
                terminal::write_lines(output, &bytes[skip..=last], color)?;
            }
            *start += (last + 1) as u64;
        } else if bytes.len() >= 128 * 1024 {
            *start += bytes.len() as u64;
        }
    }
    output.flush()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn follows_each_directory_without_replaying_other_logs() -> Result<()> {
        let agent = tempfile::tempdir()?;
        let panel = tempfile::tempdir()?;
        let path = agent.path().join("dev-client.log");
        fs::write(&path, b"agent\n")?;
        fs::write(panel.path().join("panel.log"), b"panel\n")?;
        let directories = [agent.path(), panel.path()];
        let mut offsets = vec![BTreeMap::new(); directories.len()];
        let mut out = Vec::new();
        poll_many(&directories, &mut offsets, true, &mut out, false)?;
        assert_eq!(&out, b"agent\npanel\n");
        out.clear();
        poll_many(&directories, &mut offsets, false, &mut out, false)?;
        assert!(out.is_empty());
        fs::OpenOptions::new()
            .append(true)
            .open(path)?
            .write_all(b"next\n")?;
        poll_many(&directories, &mut offsets, false, &mut out, false)?;
        assert_eq!(&out, b"next\n");
        Ok(())
    }

    #[test]
    fn keeps_offsets_through_new_day_and_partial_append() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let previous = temp.path().join("agent-2026-12-04.log");
        fs::write(&previous, b"first\npart")?;
        fs::write(temp.path().join("credentials.json"), b"not-a-log\n")?;
        let mut offsets = BTreeMap::new();
        let mut out = Vec::new();
        poll(temp.path(), &mut offsets, true, &mut out, false)?;
        assert_eq!(&out, b"first\n");
        fs::OpenOptions::new()
            .append(true)
            .open(previous)?
            .write_all(b"ial\n")?;
        fs::write(temp.path().join("worker-2026-12-05.log"), b"new\n")?;
        out.clear();
        poll(temp.path(), &mut offsets, false, &mut out, false)?;
        assert_eq!(&out, b"partial\nnew\n");
        Ok(())
    }

    #[test]
    fn colors_followed_log_without_changing_archive_or_offsets() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let archive = temp.path().join("agent-2026-12-05.log");
        let first = b"2026-12-05T20:00:00+08:00 WARN agent message ERROR\n";
        let second = b"2026-12-05T20:00:01+08:00 INFO agent next\n";
        fs::write(&archive, first)?;
        let mut offsets = BTreeMap::new();
        let mut out = Vec::new();
        poll(temp.path(), &mut offsets, true, &mut out, true)?;
        assert_eq!(
            out,
            b"2026-12-05T20:00:00+08:00 \x1b[33mWARN\x1b[0m agent message ERROR\n"
        );
        assert_eq!(fs::read(&archive)?, first);
        fs::OpenOptions::new()
            .append(true)
            .open(&archive)?
            .write_all(second)?;
        out.clear();
        poll(temp.path(), &mut offsets, false, &mut out, false)?;
        assert_eq!(out, second);
        assert_eq!(offsets[&archive], (first.len() + second.len()) as u64);
        Ok(())
    }
}
