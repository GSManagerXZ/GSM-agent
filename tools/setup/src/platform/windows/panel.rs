use super::*;
use crate::{
    panel::{ID, SETTINGS, clear_data},
    panel_updater, state,
};
use std::io::Write;
use windows_sys::Win32::System::Threading::{PROCESS_TERMINATE, TerminateProcess};

pub fn root() -> Result<PathBuf> {
    Ok(local_app_data()?.join("GSManager Panel"))
}
fn binary() -> Result<PathBuf> {
    Ok(root()?.join(state::executable(ID)))
}
fn marker() -> Result<PathBuf> {
    Ok(root()?.join("panel-owned.json"))
}
fn process_path() -> Result<PathBuf> {
    Ok(root()?.join("process.json"))
}
fn data() -> Result<PathBuf> {
    Ok(root()?.join("data"))
}

pub fn owned() -> Result<bool> {
    if !exists(&root()?, true)? {
        return Ok(false);
    }
    verify_dir(&root()?)?;
    let found = read_record::<u32>(&marker()?)?;
    ensure!(
        found.is_none() || found == Some(1),
        "无法识别面板安装归属记录"
    );
    Ok(found == Some(1))
}

pub fn prepare() -> Result<()> {
    let root = root()?;
    if !owned()? {
        ensure!(
            !exists(&root, true)? || fs::read_dir(&root)?.next().transpose()?.is_none(),
            "面板安装目录包含未登记文件，不会覆盖"
        );
        create_dir(&root)?;
        write_record(&marker()?, &1u32)?;
    }
    create_dir(&data()?)
}

pub fn command(executable: &Path) -> Result<Command> {
    ensure!(
        owned()? && executable.parent() == Some(root()?.as_path()) && controlled_file(executable)?,
        "面板程序不属于当前用户安装目录"
    );
    let mut command = Command::new(executable);
    command
        .current_dir(root()?)
        .env("GSM_PANEL_DATA_DIR", data()?)
        .env("GSM_PANEL_SETTINGS", root()?.join(SETTINGS))
        .env_remove("GSM_PANEL_TLS_CERT")
        .env_remove("GSM_PANEL_TLS_KEY")
        .env_remove("GSM_PANEL_EXTERNAL_HTTPS")
        .env_remove("GSM_PANEL_PUBLIC_ORIGIN")
        .env_remove("GSM_PANEL_LAUNCH_ACK")
        .env_remove(panel_updater::ENV);
    Ok(command)
}

pub fn register() -> Result<()> {
    ensure!(
        owned()? && controlled_file(&binary()?)?,
        "没有可托管的面板程序"
    );
    Ok(())
}

fn active(extra: u32) -> Result<Option<(u32, Handle)>> {
    if !owned()? {
        return Ok(None);
    }
    match read_record::<Run>(&process_path()?)? {
        Some(Run::Process {
            pid,
            creation: when,
        }) => {
            let raw = unsafe {
                OpenProcess(
                    PROCESS_QUERY_LIMITED_INFORMATION | SYNCHRONIZE | extra,
                    0,
                    pid,
                )
            };
            if raw.is_null() {
                let error = io::Error::last_os_error();
                if error.raw_os_error() == Some(ERROR_INVALID_PARAMETER as i32) {
                    return Ok(None);
                }
                return Err(error).context("无法核对面板进程句柄");
            }
            let handle = Handle(raw);
            if !wait(handle.0, Duration::ZERO)?
                && creation(handle.0)? == when
                && matches_binary(handle.0, &binary()?)?
            {
                return Ok(Some((pid, handle)));
            }
        }
        Some(Run::Pending { guarded: true }) => {
            let _guard = guard_open(&root()?.join("launch.guard"), false)?
                .context("面板启动记录中断且保护句柄仍被持有；未确认进程归属，不会接管")?;
        }
        Some(Run::Pending { guarded: false }) => bail!("面板启动记录缺少保护信息"),
        _ => {}
    }
    Ok(None)
}

pub use pid as preview_pid;
pub fn pid() -> Result<Option<u32>> {
    Ok(active(0)?.map(|(pid, _)| pid))
}

pub fn start() -> Result<()> {
    register()?;
    if pid()?.is_some() {
        return Ok(());
    }
    let log_dir = root()?.join("logs");
    create_dir(&log_dir)?;
    let log = tempfile::Builder::new()
        .prefix("panel-")
        .suffix(".log")
        .tempfile_in(log_dir)?;
    let (log, log_path) = log.keep()?;
    println!("面板启动日志：{}", log_path.display());
    let guard =
        guard_open(&root()?.join("launch.guard"), true)?.context("上次启动仍占用面板保护句柄")?;
    let (mut ack, ack_path) = tempfile::Builder::new()
        .prefix("start-")
        .suffix(".ack")
        .tempfile_in(root()?)?
        .keep()?;
    let mut command = command(&binary()?)?;
    command
        .creation_flags(CREATE_NO_WINDOW)
        .env(panel_updater::ENV, panel_updater::directory()?)
        .env("GSM_PANEL_LAUNCH_ACK", &ack_path)
        .stdin(guard)
        .stdout(log.try_clone()?)
        .stderr(log);
    write_record(&process_path()?, &Run::Pending { guarded: true })?;
    let child = command.spawn();
    drop(command);
    let mut child = match child {
        Ok(child) => child,
        Err(error) => {
            drop(ack);
            state::remove_file(&ack_path)?;
            return Err(error).context("无法启动当前用户的面板后台进程");
        }
    };
    let save = (|| -> Result<()> {
        write_record(
            &process_path()?,
            &Run::Process {
                pid: child.id(),
                creation: creation(child.as_raw_handle())?,
            },
        )?;
        ack.write_all(b"ready\n")?;
        ack.sync_all()?;
        Ok(())
    })();
    drop(ack);
    if let Err(error) = save {
        let _ = child.kill();
        let _ = child.wait();
        state::remove_file(&ack_path)?;
        return Err(error);
    }
    Ok(())
}

pub fn stop() -> Result<()> {
    if let Some((_, handle)) = active(PROCESS_TERMINATE)? {
        if unsafe { TerminateProcess(handle.0, 0) } == 0 && !wait(handle.0, Duration::ZERO)? {
            return Err(io::Error::last_os_error()).context("无法停止已核对归属的面板进程");
        }
        ensure!(
            wait(handle.0, STOP_TIMEOUT)?,
            "等待面板原进程退出超时，未切换程序"
        );
    }
    if owned()? && controlled_file(&process_path()?)? {
        state::remove_file(&process_path()?)?;
    }
    Ok(())
}

pub(crate) fn updater_layout(path: &Path, create: bool) -> Result<bool> {
    if !updater_directory(path, create)? {
        return Ok(false);
    }
    for name in ["inbox", "results", "private"] {
        if !updater_directory(&path.join(name), create)? {
            return Ok(false);
        }
    }
    Ok(true)
}

pub(crate) fn updater_file(path: &Path) -> Result<bool> {
    controlled_file(path)
}

pub(crate) fn updater_readable(_file: &File) -> Result<()> {
    Ok(()) // 继承安装账号和 SYSTEM 专用的目录 DACL。
}

pub(crate) fn updater_input(path: &Path) -> Result<File> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::{FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ};
    let file = fs::OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)?;
    let meta = file.metadata()?;
    ensure!(
        meta.is_file() && meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0,
        "收件箱交接不能是重解析点或非普通文件"
    );
    check_link_count(&file, path)?;
    Ok(file)
}

pub(crate) fn same_input(a: &fs::Metadata, file: &File, path: &Path) -> Result<bool> {
    check_link_count(file, path)?;
    let b = file.metadata()?;
    Ok(a.len() == b.len() && a.modified()? == b.modified()?)
}

pub(crate) fn move_updater_file(source: &Path, dest: &Path, replace: bool) -> io::Result<()> {
    use windows_sys::Win32::Storage::FileSystem::{
        MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW,
    };
    let encode = |path| winpath(path).map_err(io::Error::other);
    let source = encode(source)?;
    let dest = encode(dest)?;
    let flags = MOVEFILE_WRITE_THROUGH
        | if replace {
            MOVEFILE_REPLACE_EXISTING
        } else {
            0
        };
    if unsafe { MoveFileExW(source.as_ptr(), dest.as_ptr(), flags) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

pub(crate) fn register_updater(_path: &Path) -> Result<()> {
    Ok(()) // 当前安装账号由面板唤醒固定执行器，不登记服务或提升权限。
}

pub(crate) fn unregister_updater(_path: &Path) -> Result<()> {
    Ok(())
}

pub fn unregister() -> Result<()> {
    stop()
}
pub fn remove_data() -> Result<()> {
    if exists(&data()?, true)? {
        verify_dir(&data()?)?;
        clear_data(&data()?)?;
    }
    Ok(())
}

#[cfg(test)]
mod updater_tests {
    use super::*;

    #[test]
    fn updater_input_rejects_hard_links_and_blocks_writers() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let source = temp.path().join("archive");
        let link = temp.path().join("link");
        fs::write(&source, b"payload")?;
        fs::hard_link(&source, &link)?;
        assert!(updater_input(&link).is_err());
        fs::remove_file(link)?;
        let opened = updater_input(&source)?;
        assert!(fs::OpenOptions::new().write(true).open(&source).is_err());
        assert!(same_input(&opened.metadata()?, &opened, &source)?);
        assert!(updater_input(temp.path()).is_err());
        Ok(())
    }
}
