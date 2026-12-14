use super::*;
use crate::panel_updater::{COMMAND, executable, sync_dir};
use std::os::{fd::AsRawFd, unix::fs::OpenOptionsExt};

const BASE: &str = "/etc/systemd/system";
const SERVICE: &str = "gsm-panel-updater.service";
const WATCH: &str = "gsm-panel-updater.path";
const TIMER: &str = "gsm-panel-updater.timer";

pub(crate) fn updater_layout(root: &Path, create: bool) -> Result<bool> {
    require_admin()?;
    ensure!(owned()?, "面板更新目录不属于已登记的安装");
    if !create && !state::directory(root)? {
        return Ok(false);
    }
    if create {
        create_dir(root, 0o755)?;
        create_dir(&root.join("results"), 0o755)?;
        create_dir(&root.join("private"), 0o700)?;
    }
    for (path, mode) in [
        (root.to_owned(), 0o755),
        (root.join("results"), 0o755),
        (root.join("private"), 0o700),
    ] {
        if !state::directory(&path)? {
            return Ok(false);
        }
        verify_dir(&path)?;
        ensure!(
            fs::symlink_metadata(path)?.mode() & 0o777 == mode,
            "面板更新受保护目录权限不符"
        );
    }
    let (uid, gid) = system_account(USER, HOME, false)?;
    let inbox = root.join("inbox");
    if !state::directory(&inbox)? {
        if !create {
            return Ok(false);
        }
        let prepared = tempfile::tempdir_in(root)?;
        fs::set_permissions(prepared.path(), fs::Permissions::from_mode(0o700))?;
        std::os::unix::fs::chown(prepared.path(), Some(uid), Some(gid))?;
        move_updater_file(prepared.path(), &inbox, false)?;
        sync_dir(root)?;
    }
    let meta = fs::symlink_metadata(inbox)?;
    ensure!(
        meta.is_dir()
            && meta.uid() == uid
            && meta.gid() == gid
            && meta.mode() & 0o777 == 0o700
            && meta.dev() == fs::metadata(root.join("private"))?.dev(),
        "面板收件箱必须为专用账号私有的同文件系统目录"
    );
    Ok(true)
}

pub(crate) fn updater_file(path: &Path) -> Result<bool> {
    controlled_file(path)
}

pub(crate) fn updater_readable(file: &fs::File) -> Result<()> {
    file.set_permissions(fs::Permissions::from_mode(0o644))?;
    Ok(())
}

pub(crate) fn updater_input(path: &Path) -> Result<fs::File> {
    open_intake(path, system_account(USER, HOME, false)?)
}

fn open_intake(path: &Path, (uid, gid): (u32, u32)) -> Result<fs::File> {
    let pin = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_PATH | libc::O_NOFOLLOW)
        .open(path)?;
    let meta = pin.metadata()?;
    ensure!(
        meta.is_file()
            && meta.nlink() == 1
            && meta.uid() == uid
            && meta.gid() == gid
            && meta.mode() & 0o077 == 0,
        "收件箱交接须为面板账号私有、单链接常规文件"
    );
    // 仅在确认真实类型之后读取同一 inode，不打开被伪装为交接的 FIFO 或设备。
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(format!("/proc/self/fd/{}", pin.as_raw_fd()))?;
    ensure!(same_input(&meta, &file, path)?, "交接文件在打开时发生变化");
    Ok(file)
}

pub(crate) fn same_input(a: &fs::Metadata, file: &fs::File, _path: &Path) -> Result<bool> {
    let b = file.metadata()?;
    Ok(a.dev() == b.dev()
        && a.ino() == b.ino()
        && b.nlink() == 1
        && a.uid() == b.uid()
        && a.gid() == b.gid()
        && a.mode() == b.mode()
        && a.len() == b.len()
        && a.mtime() == b.mtime()
        && a.mtime_nsec() == b.mtime_nsec()
        && a.ctime() == b.ctime()
        && a.ctime_nsec() == b.ctime_nsec())
}

pub(crate) fn move_updater_file(source: &Path, dest: &Path, replace: bool) -> std::io::Result<()> {
    if !replace && fs::symlink_metadata(dest).is_ok() {
        // 目标只在安装锁和 root 保护目录内创建，不存在非特权写入者。
        return Err(std::io::ErrorKind::AlreadyExists.into());
    }
    fs::rename(source, dest)
}

fn units(root: &Path) -> Result<[(&'static str, String); 3]> {
    let executable = quote_systemd(executable()?.as_os_str());
    let marker = "# GSManager Panel setup updater registration";
    Ok([
        (
            SERVICE,
            format!(
                "{marker}\n[Unit]\nDescription=GSManager Panel update executor\n\n[Service]\nType=oneshot\nUser=root\nUMask=0077\nNoNewPrivileges=yes\nExecStart=:{executable} {COMMAND}\nTimeoutStartSec=10min\n"
            ),
        ),
        (
            WATCH,
            format!(
                "{marker}\n[Unit]\nDescription=GSManager Panel update handoff\n\n[Path]\nPathChanged={}/inbox\nUnit={SERVICE}\n\n[Install]\nWantedBy=multi-user.target\n",
                root.display()
            ),
        ),
        (
            TIMER,
            format!(
                "{marker}\n[Unit]\nDescription=GSManager Panel update reconciliation\n\n[Timer]\nOnBootSec=45s\nOnUnitInactiveSec=60s\nUnit={SERVICE}\n\n[Install]\nWantedBy=timers.target\n"
            ),
        ),
    ])
}

fn verify_unit(name: &str, path: &Path, content: &str) -> Result<bool> {
    let owned = controlled_file(path)?;
    if owned {
        ensure!(
            fs::read_to_string(path)? == content,
            "同名面板更新单元不属于安装器：{name}"
        );
    }
    let info = super::super::runner::properties(name)?;
    ensure!(
        info.get("DropInPaths").is_none_or(String::is_empty)
            && match info.get("LoadState").map(String::as_str) {
                Some("not-found") => info.get("FragmentPath").is_none_or(String::is_empty),
                Some("loaded") if owned => info
                    .get("FragmentPath")
                    .is_some_and(|loaded| Path::new(loaded) == path),
                _ => false,
            },
        "systemd 实际加载的面板更新单元与安装登记不符：{name}"
    );
    Ok(owned)
}

pub(crate) fn quiesce_updater(root: &Path) -> Result<()> {
    let [service, watch, timer] = units(root)?;
    for (name, content) in [watch, timer, service] {
        if verify_unit(name, &Path::new(BASE).join(name), &content)? {
            systemctl(&["stop", "--", name])?;
        }
    }
    Ok(())
}

pub(crate) fn register_updater(root: &Path) -> Result<()> {
    ensure!(
        fs::symlink_metadata(executable()?)?.mode() & 0o111 == 0o111,
        "面板更新执行器缺少执行权限，请从本机入口修复"
    );
    let units = units(root)?;
    let mut missing = Vec::new();
    for (name, content) in &units {
        let path = Path::new(BASE).join(name);
        if !verify_unit(name, &path, content)? {
            missing.push((path, content));
        }
    }
    for (path, content) in missing {
        use std::io::Write;
        let mut temp = tempfile::NamedTempFile::new_in(BASE)?;
        temp.write_all(content.as_bytes())?;
        updater_readable(temp.as_file())?;
        temp.as_file().sync_all()?;
        temp.persist_noclobber(path)?;
    }
    sync_dir(Path::new(BASE))?;
    systemctl(&["daemon-reload"])?;
    for (name, _) in &units {
        super::super::runner::verify_loaded(name, &Path::new(BASE).join(name))?;
    }
    systemctl(&["enable", "--now", "--", WATCH, TIMER])?;
    for name in [WATCH, TIMER] {
        systemctl(&["is-active", "--", name])?;
    }
    Ok(())
}

pub(crate) fn unregister_updater(root: &Path) -> Result<()> {
    let mut owned = Vec::new();
    for (name, content) in units(root)? {
        let path = Path::new(BASE).join(name);
        if verify_unit(name, &path, &content)? {
            owned.push((name, path));
        }
    }
    for (name, _) in &owned {
        if *name != SERVICE {
            systemctl(&["disable", "--now", "--", name])?;
        }
    }
    for (_, path) in &owned {
        state::remove_file(path)?;
    }
    if !owned.is_empty() {
        sync_dir(Path::new(BASE))?;
        systemctl(&["daemon-reload"])?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn watches_edges_and_repairs_after_interruption_without_level_trigger() -> Result<()> {
        let root = crate::panel_updater::directory()?;
        let [(service, command), (watch, path), (timer, recovery)] = units(&root)?;
        assert_eq!((service, watch, timer), (SERVICE, WATCH, TIMER));
        assert!(command.contains("User=root\n") && command.contains(COMMAND));
        assert!(path.contains("PathChanged=") && !path.contains("PathExists="));
        assert!(recovery.contains("OnUnitInactiveSec=60s"));
        Ok(())
    }

    #[test]
    fn opens_only_stable_private_single_link_files() -> Result<()> {
        use std::os::unix::fs::symlink;
        let temp = tempfile::tempdir()?;
        let path = temp.path().join("file");
        let link = temp.path().join("link");
        let mut writer = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)?;
        let meta = writer.metadata()?;
        let owner = (meta.uid(), meta.gid());
        fs::hard_link(&path, &link)?;
        assert!(open_intake(&path, owner).is_err());
        fs::remove_file(&link)?;
        symlink(&path, &link)?;
        assert!(open_intake(&link, owner).is_err());
        assert!(open_intake(temp.path(), owner).is_err());
        let opened = open_intake(&path, owner)?;
        let before = opened.metadata()?;
        assert!(same_input(&before, &opened, &path)?);
        use std::io::Write;
        writer.write_all(b"changed")?;
        assert!(!same_input(&before, &opened, &path)?);
        Ok(())
    }
}
