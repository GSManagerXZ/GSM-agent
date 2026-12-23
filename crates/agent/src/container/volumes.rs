use super::*;
use std::{
    fs::File,
    io::Write,
    os::{
        fd::AsRawFd,
        unix::fs::{DirBuilderExt, FileTypeExt, PermissionsExt, chown},
    },
};

pub(super) fn protected(path: &Path, directory: bool) -> Result<()> {
    ensure!(
        path.is_absolute() && path.canonicalize()? == path,
        "镜像管理路径必须是绝对实路径：{}",
        path.display()
    );
    for item in path.ancestors() {
        let meta = fs::symlink_metadata(item)?;
        ensure!(
            meta.uid() == 0
                && meta.mode() & 0o022 == 0
                && if item == path && !directory {
                    meta.is_file()
                } else {
                    meta.is_dir()
                },
            "管理路径必须由 root 持有且不可被其他身份改写：{}",
            item.display()
        );
    }
    Ok(())
}

fn mount(path: &Path) -> Result<String> {
    let dir = File::open(path)?;
    ensure!(
        fs::symlink_metadata(path)?.is_dir(),
        "挂载目标不是目录：{}",
        path.display()
    );
    let info = fs::read_to_string(format!("/proc/self/fdinfo/{}", dir.as_raw_fd()))?;
    info.lines()
        .find_map(|line| line.strip_prefix("mnt_id:"))
        .map(|id| id.trim().to_owned())
        .context("无法取得实际挂载编号")
}

fn require_data_group(path: &Path, expected: u32) -> Result<()> {
    let meta = fs::symlink_metadata(path)?;
    ensure!(
        meta.gid() == expected,
        "游戏卷组 ID={} 与容器配置 dataGid={} 不一致；未启动，请按实际共享组重新配置卷",
        meta.gid(),
        expected
    );
    Ok(())
}

fn prepare_jdk(volume: &Path, state: &Path, uid: u32, gid: u32) -> Result<()> {
    let dir = volume.join("java-v1");
    if !dir.try_exists()? {
        fs::DirBuilder::new().mode(0o750).create(&dir)?;
        chown(&dir, Some(uid), Some(gid))?;
    }
    let meta = fs::symlink_metadata(&dir)?;
    ensure!(
        meta.is_dir() && meta.uid() == uid && meta.gid() == gid && meta.mode() & 0o7777 == 0o750,
        "节点卷 java-v1 必须为管理 UID 持有、数据组只读的 0750 目录，未改写已有权限，请核对卷后重试"
    );
    // 发布和卸载都要与私有暂存区原子重命名，不能跨越子挂载。
    let parent = mount(volume)?;
    ensure!(
        mount(&dir)? == parent && mount(state)? == parent,
        "JDK 目录和私有状态必须在同一节点卷内，请移除额外挂载后重试"
    );
    Ok(())
}

fn separate_mounts(info: &str, node: &str, data: &str) -> Result<()> {
    // 两个容器内路径可能把宿主同一目录树的不同层级分别绑定进来。
    let source = |id: &str| -> Result<(&str, &Path)> {
        for line in info.lines() {
            let mut fields = line.split_ascii_whitespace();
            if fields.next() == Some(id) {
                let device = fields.nth(1).context("挂载设备编号缺失")?;
                return Ok((device, Path::new(fields.next().context("挂载根缺失")?)));
            }
        }
        anyhow::bail!("无法核对挂载 {id} 的来源")
    };
    let (a, left) = source(node)?;
    let (b, right) = source(data)?;
    ensure!(
        a != b || !(left.starts_with(right) || right.starts_with(left)),
        "节点和游戏卷在同一文件系统上相互包含，文件授权可能覆盖管理数据"
    );
    Ok(())
}

pub(super) fn prepare(state: &Path, options: &Options) -> Result<File> {
    let volume = state.parent().context("缺少节点持久卷")?;
    ensure!(
        state.file_name().is_some_and(|s| s == "state") && !volume.starts_with("/data"),
        "--state 应为独立节点卷下的 state 子目录"
    );
    protected(volume, true)?;
    let data = Path::new("/data");
    let (node_mount, data_mount) = (mount(volume)?, mount(data)?);
    require_data_group(data, options.data_gid)?;
    ensure!(
        data_mount != mount(Path::new("/"))?
            && node_mount != mount(volume.parent().context("根目录不能作为节点卷")?)?,
        "必须分别挂载 /data 与节点持久卷，不能使用容器临时层"
    );
    separate_mounts(
        &fs::read_to_string("/proc/self/mountinfo")?,
        &node_mount,
        &data_mount,
    )?;
    let lease = File::open(volume)?;
    lease
        .try_lock()
        .context("已有容器入口持有该节点卷，未启动第二个节点")?;
    if !state.try_exists()? {
        ensure!(
            !volume.join("file-grant.json").try_exists()?,
            "节点卷缺少原状态，拒绝重新生成接入材料"
        );
        fs::DirBuilder::new().mode(0o700).create(state)?;
        chown(state, Some(options.agent_uid), Some(options.data_gid))?;
    }
    let stored = fs::symlink_metadata(state)?;
    ensure!(
        stored.is_dir() && stored.uid() == options.agent_uid && stored.mode() & 0o7777 == 0o700,
        "节点状态必须是管理 UID 私有的 0700 目录，未改写存量权限"
    );
    if volume.join("file-grant.json").try_exists()? {
        ensure!(
            state.join("node-identity.json").try_exists()?,
            "原节点身份缺失，拒绝生成新身份，请恢复节点卷"
        );
    } else {
        ensure!(
            !state.join("container-image.json").try_exists()?,
            "已初始化的容器缺少文件授权记录，请恢复原节点卷，未重新授权"
        );
    }
    if std::env::var_os("GSM_CONTAINER_JDK_ROOT").is_none() {
        prepare_jdk(volume, state, options.agent_uid, options.data_gid)
            .context("准备受管 JDK 目录失败，请核对节点卷后重试")?;
    }
    Ok(lease)
}

pub(super) fn writable(root: &Path) -> Result<()> {
    let mut file = tempfile::NamedTempFile::new_in(root).context("创建写入探针失败")?;
    file.write_all(b"1")?;
    let mut replacement = tempfile::NamedTempFile::new_in(root)?;
    replacement.write_all(b"2")?;
    replacement
        .persist(file.path())
        .context("原子替换探针失败")?;
    file.close().context("删除探针失败")
}

#[derive(Serialize, Deserialize)]
struct Grant {
    node: String,
    dev: u64,
    ino: u64,
    generation: String,
}

pub(super) fn register(state: &Path, node: Uuid, dev: u64, ino: u64) -> Result<String> {
    let path = state.parent().unwrap().join("file-grant.json");
    let id = node.simple().to_string();
    let grant = if path.try_exists()? {
        protected(&path, false)?;
        let saved: Grant = store::read_json(&path)?;
        ensure!(
            saved.node == id
                && saved.dev == dev
                && saved.ino == ino
                && Uuid::parse_str(&saved.generation).is_ok(),
            "原节点或 /data 绑定对象已变化，请恢复原卷；未扩大授权或更换代次"
        );
        saved
    } else {
        let grant = Grant {
            node: id.clone(),
            dev,
            ino,
            generation: Uuid::new_v4().to_string(),
        };
        store::write_json(&path, &grant)?;
        grant
    };
    for directory in ["/etc/gsm", "/etc/gsm/file-manager", "/run/gsm-file-manager"] {
        let dir = Path::new(directory);
        protected(dir.parent().unwrap(), true)?;
        store::ensure_dir(dir)?;
        protected(dir, true)?;
    }
    let socket = format!("/run/gsm-file-manager/{id}.sock");
    match fs::symlink_metadata(&socket) {
        Ok(meta) => {
            ensure!(
                meta.file_type().is_socket()
                    && matches!(std::os::unix::net::UnixStream::connect(&socket), Err(ref e) if e.kind() == io::ErrorKind::ConnectionRefused),
                "文件执行器端点仍在使用或不可确认，未覆盖"
            );
            fs::remove_file(&socket)?;
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => (),
        Err(e) => return Err(e.into()),
    }
    let registration = PathBuf::from(format!("/etc/gsm/file-manager/{id}.json"));
    store::write_json(
        &registration,
        &serde_json::json!({"socket":socket,"executorUid":0,"generation":grant.generation,"root":"/data"}),
    )?;
    fs::set_permissions(registration, fs::Permissions::from_mode(0o644))?;
    Ok(grant.generation)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn container_requires_the_configured_shared_data_group() -> Result<()> {
        if unsafe { libc::geteuid() } != 0 {
            return Ok(());
        }
        let temp = tempfile::tempdir()?;
        chown(temp.path(), None, Some(30123))?;
        require_data_group(temp.path(), 30123)?;
        assert!(require_data_group(temp.path(), 30124).is_err());
        Ok(())
    }

    #[test]
    fn container_mounts_reject_nested_sources_not_neighbors() {
        let info = "1 0 8:1 /games /data\n2 0 8:1 /games/node /node\n3 0 8:1 /games-node /node\n4 0 8:2 /games /node";
        assert!(separate_mounts(info, "1", "2").is_err());
        assert!(separate_mounts(info, "2", "1").is_err());
        assert!(separate_mounts(info, "3", "1").is_ok());
        assert!(separate_mounts(info, "4", "1").is_ok());
    }

    #[test]
    fn container_volume_permissions() -> Result<()> {
        if unsafe { libc::geteuid() } != 0 {
            // 子进程只操作测试创建并继承的临时工作目录。
            if std::env::var_os("GSM_VOLUME_TEST").is_some() {
                assert!(writable(Path::new("/proc/self/cwd/existing")).is_err());
                let temp = tempfile::NamedTempFile::new_in("writable")?;
                let denied = temp.persist("existing/save").unwrap_err();
                assert_eq!(denied.error.kind(), io::ErrorKind::PermissionDenied);
                assert_eq!(
                    fs::remove_file("existing/save").unwrap_err().kind(),
                    io::ErrorKind::PermissionDenied
                );
                writable(Path::new("/proc/self/cwd/writable"))?;
                assert!(fs::read("state/identity").is_err());
                let jdk = Path::new("/proc/self/cwd/java-v1");
                assert!(fs::read_dir(jdk).is_ok());
                assert_eq!(writable(jdk).is_ok(), unsafe { libc::geteuid() } == 30124);
            }
            return Ok(());
        }
        let temp = tempfile::tempdir()?;
        let path = temp.path();
        fs::set_permissions(path, fs::Permissions::from_mode(0o755))?;
        for (name, mode) in [("existing", 0o755), ("writable", 0o770), ("state", 0o700)] {
            fs::DirBuilder::new().mode(mode).create(path.join(name))?;
            fs::set_permissions(path.join(name), fs::Permissions::from_mode(mode))?;
        }
        fs::write(path.join("state/identity"), "private")?;
        fs::write(path.join("existing/save"), "keep")?;
        chown(path.join("writable"), None, Some(30123))?;
        prepare_jdk(path, &path.join("state"), 30124, 30123)?;
        prepare_jdk(path, &path.join("state"), 30124, 30123)?;
        assert!(prepare_jdk(path, &path.join("state"), 30125, 30123).is_err());
        let binary = File::open(std::env::current_exe()?)?;
        let program = PathBuf::from(format!("/proc/self/fd/{}", binary.as_raw_fd()));
        for uid in [30124, 30125, 30126] {
            let result = supervisor::unprivileged(&program, uid, uid, 30123)
                .current_dir(path)
                .env("GSM_VOLUME_TEST", "1")
                .args([
                    "--exact",
                    "container::volumes::tests::container_volume_permissions",
                ])
                .status()?;
            ensure!(result.success(), "写入身份 {uid} 未通过权限检查");
        }
        assert_eq!(fs::read_to_string(path.join("existing/save"))?, "keep");
        assert_eq!(fs::read_dir(path.join("writable"))?.count(), 0);
        fs::set_permissions(path.join("java-v1"), fs::Permissions::from_mode(0o770))?;
        assert!(prepare_jdk(path, &path.join("state"), 30124, 30123).is_err());
        Ok(())
    }
}
