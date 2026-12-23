//! 原生 Runner 是绑定与运行代次的所有者；只在其保存/启动临界区撤下受管安装。
use super::{Fault, Inner, Service, State, store, writable};
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File},
    io,
    path::Path,
};
use uuid::Uuid;

pub(crate) const GUARD: &str =
    "[JDK_GUARD_UNAVAILABLE] 未确认原生 Runner 的卸载保护，请排空旧 Runner 并重新加载";
const BOUND: &str = "[JDK_BOUND] 仍有原生实例绑定此 JDK，请先解除绑定";
const IN_USE: &str = "[JDK_IN_USE] 启动中或正在运行的原生代次仍使用此 JDK，请先停止";
const USAGE_UNKNOWN: &str =
    "[JDK_USAGE_UNKNOWN] 无法确认旧代或未受隔离的进程已全部退出，未移除 JDK";
const NOT_MANAGED: &str = "[JDK_NOT_MANAGED] 找不到可确认属于本节点的受管 JDK 安装，未移除";
const BUSY: &str = "[JDK_BUSY] 此 JDK 安装或卸载在途，或安装维护锁不可用，未移除";
const UNKNOWN: &str =
    "[JDK_OUTCOME_UNKNOWN] 未确认安装目录已完整移除，请核对原任务与清单，不要重发";

#[derive(Clone, Default, Deserialize, Serialize)]
pub(crate) struct Usage {
    // None 是已核验的未绑定代次；没有记录的旧活动代次不能被当成未绑定。
    pub(super) runs: BTreeMap<Uuid, Option<Uuid>>,
    legacy: BTreeSet<Uuid>,
    unavailable: bool,
}

impl Usage {
    pub(super) fn recover(data: &mut store::Data, state: &Path, boot: Option<&str>) {
        let rebooted = matches!((data.last_host_boot_id.as_deref(), boot),
            (Some(prior), Some(now)) if !prior.is_empty() && !now.is_empty() && prior != now);
        if rebooted {
            data.jdk_usage = Some(Self::default());
        } else if data
            .jdk_usage
            .as_ref()
            .is_none_or(|usage| usage.unavailable)
        {
            let mut usage = data.jdk_usage.take().unwrap_or_default();
            // 旧 Linux Runner 未记录脚本脱离会话之后的环境；升级时已存在的 UUID 无法回溯。
            if cfg!(target_os = "linux") {
                match managed_ids(state) {
                    Ok(ids) => {
                        usage.legacy.extend(ids);
                        usage.unavailable = false;
                    }
                    Err(_) => usage.unavailable = true,
                }
            }
            data.jdk_usage = Some(usage);
        }
    }

    fn check(inner: &Inner, id: Uuid) -> Result<(), Fault> {
        let usage = inner
            .data
            .jdk_usage
            .as_ref()
            .filter(|usage| !usage.unavailable)
            .ok_or_else(|| Fault::unavailable(GUARD))?;
        if inner
            .data
            .instances
            .values()
            .any(|instance| instance.config.environment_id.flatten() == Some(id))
        {
            return Err(Fault::unavailable(BOUND));
        }
        if inner.launching_jdks.values().any(|jdk| *jdk == id) {
            return Err(Fault::unavailable(IN_USE));
        }
        let mut unknown = usage.legacy.contains(&id);
        for instance in inner
            .data
            .instances
            .values()
            .filter(|instance| instance.state.busy())
        {
            match instance
                .run
                .as_ref()
                .and_then(|run| usage.runs.get(&run.run_id))
            {
                Some(Some(jdk)) if *jdk == id && instance.state != State::Unknown => {
                    return Err(Fault::unavailable(IN_USE));
                }
                None => unknown = true,
                _ => (),
            }
        }
        // 固化的 pin 与当前配置、实例是否尚存在均无关；仅确认整个运行边界为空才可解除。
        if unknown || usage.runs.values().any(|jdk| *jdk == Some(id)) {
            return Err(Fault::unavailable(USAGE_UNKNOWN));
        }
        Ok(())
    }
}

fn managed_ids(state: &Path) -> Result<BTreeSet<Uuid>> {
    let root = gsm_java_home::installations(state)?;
    match fs::symlink_metadata(&root) {
        Ok(meta) => ensure!(plain_dir(&meta), "JDK 根目录不是普通目录"),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(BTreeSet::new()),
        Err(error) => return Err(error.into()),
    }
    let mut ids = BTreeSet::new();
    for entry in fs::read_dir(root)? {
        if let Ok(id) = Uuid::parse_str(&entry?.file_name().to_string_lossy()) {
            ids.insert(id);
        }
    }
    Ok(ids)
}

impl Service {
    pub(super) fn jdk_guard(&self, id: Option<Uuid>) -> super::Answer {
        let Some(id) = id else {
            let inner = self.inner.lock().unwrap();
            return Ok(json!({"ready": !inner.retiring
                && inner.data.jdk_usage.as_ref().is_some_and(|usage| !usage.unavailable)
                && mount_id(&self.path).is_ok()}));
        };
        if gsm_java_home::image_managed() {
            return Err(Fault::unavailable(NOT_MANAGED));
        }
        if id.is_nil() {
            return Err(Fault::invalid(NOT_MANAGED));
        }
        // 预检只读；重新持同一 Runner 锁检查后才原子撤下，不能使用请求路径或预检授权。
        {
            let inner = self.inner.lock().unwrap();
            writable(&inner).map_err(|_| Fault::unavailable(GUARD))?;
            Usage::check(&inner, id)?;
        }
        let root =
            gsm_java_home::installations(&self.path).map_err(|_| Fault::unavailable(GUARD))?;
        let source = root.join(id.to_string());
        let not_managed = |_| Fault::unavailable(NOT_MANAGED);
        let root_meta = fs::symlink_metadata(&root).map_err(not_managed)?;
        let source_meta = fs::symlink_metadata(&source).map_err(not_managed)?;
        if !plain_dir(&root_meta) || !plain_dir(&source_meta) {
            return Err(Fault::unavailable(NOT_MANAGED));
        }
        // 受管归档可以含符号链接；只解除链接，不递归进入挂载点、junction 或重解析目录。
        let boundary = mount_id(&self.path).map_err(|_| Fault::unavailable(GUARD))?;
        let checked = (|| {
            ensure!(boundary == mount_id(&root)?, "JDK 根被挂载重定向");
            check_tree(&source, boundary)?;
            gsm_java_home::read(&self.path, id)
        })()
        .map_err(|_| Fault::unavailable(NOT_MANAGED))?;
        let _install = install_lock(&gsm_java_home::root(&self.path), &checked)
            .map_err(|_| Fault::unavailable(BUSY))?;
        let quarantine =
            store::directory(&self.path).join(format!(".jdk-uninstall-{}", Uuid::new_v4()));
        let private = quarantine.join("jdk");
        {
            let inner = self.inner.lock().unwrap();
            writable(&inner).map_err(|_| Fault::unavailable(GUARD))?;
            Usage::check(&inner, id)?;
            // 安装锁覆盖同版本复用和发布，旧 Java 插件也用这一把锁。
            if !gsm_java_home::read(&self.path, id).is_ok_and(|item| {
                item.fingerprint == checked.fingerprint
                    && item.provider == checked.provider
                    && item.major == checked.major
                    && item.channel == checked.channel
            }) {
                return Err(Fault::unavailable(NOT_MANAGED));
            }
            crate::activation::private_directory(&quarantine)
                .map_err(|_| Fault::unavailable(BUSY))?;
            if fs::rename(&source, &private).is_err() {
                let _ = fs::remove_dir(&quarantine);
                return Err(Fault::unknown(UNKNOWN));
            }
        }
        // 在隔离位置重新核实，检查失败保留隔离内容，不跟进后来改写的挂载或重解析项。
        if !fs::symlink_metadata(&private).is_ok_and(|meta| plain_dir(&meta))
            || check_tree(&private, boundary).is_err()
        {
            return Err(Fault::unknown(UNKNOWN));
        }
        fs::remove_dir_all(&private).map_err(|_| Fault::unknown(UNKNOWN))?;
        fs::remove_dir(&quarantine).map_err(|_| Fault::unknown(UNKNOWN))?;
        #[cfg(unix)]
        for directory in [&root, &store::directory(&self.path)] {
            File::open(directory)
                .and_then(|file| file.sync_all())
                .map_err(|_| Fault::unknown(UNKNOWN))?;
        }
        if !matches!(fs::symlink_metadata(&source), Err(error) if error.kind() == io::ErrorKind::NotFound)
        {
            return Err(Fault::unknown(UNKNOWN));
        }
        Ok(json!({"environmentId":id,"removed":true}))
    }
}

fn install_lock(root: &Path, item: &gsm_java_home::Installation) -> Result<File> {
    ensure!(
        matches!(&*item.provider, "sponsor" | "adoptium" | "azul")
            && matches!(&*item.channel, "ga" | "ea")
            && item.major > 0,
        "JDK 安装目标异常"
    );
    let path = root.join(format!(
        ".{}-{}-{}.lock",
        item.provider, item.major, item.channel
    ));
    let mut options = fs::OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.custom_flags(windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let file = options.open(path)?;
    let meta = file.metadata()?;
    ensure!(
        meta.is_file() && !redirected(&meta),
        "JDK 安装锁不是普通文件"
    );
    fs2::FileExt::try_lock_exclusive(&file)?;
    Ok(file)
}

fn plain_dir(meta: &fs::Metadata) -> bool {
    meta.is_dir() && !redirected(meta)
}
fn redirected(meta: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        meta.file_attributes() & 0x400 != 0
    }
    #[cfg(unix)]
    meta.file_type().is_symlink()
}

fn check_tree(path: &Path, mount: u64) -> Result<()> {
    let meta = fs::symlink_metadata(path)?;
    ensure!(mount_id(path)? == mount, "JDK 包含挂载点");
    if meta.file_type().is_symlink() {
        return Ok(());
    }
    ensure!(!redirected(&meta), "JDK 包含重解析项");
    if meta.is_dir() {
        for entry in fs::read_dir(path)? {
            check_tree(&entry?.path(), mount)?;
        }
    } else {
        ensure!(meta.is_file(), "JDK 包含不明文件类型");
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn mount_id(path: &Path) -> Result<u64> {
    use std::os::unix::ffi::OsStrExt;
    let name = std::ffi::CString::new(path.as_os_str().as_bytes())?;
    let mut stat = std::mem::MaybeUninit::<libc::statx>::zeroed();
    let rc = unsafe {
        libc::syscall(
            libc::SYS_statx,
            libc::AT_FDCWD,
            name.as_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
            libc::STATX_MNT_ID,
            stat.as_mut_ptr(),
        )
    };
    if rc != 0 {
        return Err(io::Error::last_os_error().into());
    }
    let stat = unsafe { stat.assume_init() };
    ensure!(
        stat.stx_mask & libc::STATX_MNT_ID != 0,
        "内核无法确认 JDK 挂载边界"
    );
    Ok(stat.stx_mnt_id)
}

#[cfg(windows)]
fn mount_id(_: &Path) -> Result<u64> {
    // Windows 卷挂载点属于重解析目录，在递归前由 redirected 拦截。
    Ok(0)
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::{
        model::{Run, Save},
        wire::Fault,
    };
    use std::sync::Barrier;

    pub(crate) fn fixture(state: &Path) -> (Uuid, std::path::PathBuf) {
        let id = Uuid::new_v4();
        let home = gsm_java_home::installations(state)
            .unwrap()
            .join(id.to_string());
        fs::create_dir_all(home.join("bin")).unwrap();
        for tool in ["java", "javac"] {
            let executable = gsm_java_home::tool(&home, tool);
            fs::write(&executable, "#!/bin/sh\nid -u\n").unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(executable, fs::Permissions::from_mode(0o755)).unwrap();
            }
        }
        fs::write(home.join("release"), "JAVA_VERSION=21").unwrap();
        let fingerprint = gsm_java_home::fingerprint(&home).unwrap();
        let manifest = json!({"schema":1,"environmentId":id,"version":"21","major":21,"provider":"azul","channel":"ga","os":std::env::consts::OS,"arch":std::env::consts::ARCH,"archiveSha256":"0".repeat(64),"fingerprint":fingerprint});
        fs::write(home.join(gsm_java_home::MANIFEST), manifest.to_string()).unwrap();
        (id, home)
    }

    fn config(instance: Option<Uuid>, jdk: Option<Uuid>) -> Save {
        let mut value = json!({"name":"fixture","config":{"mode":"native","program":"never-executed","args":[],"environmentId":jdk}});
        if let Some(id) = instance {
            value["instanceId"] = json!(id);
        }
        serde_json::from_value(value).unwrap()
    }

    fn blocked(error: Fault, key: &str) {
        assert!(error.message.starts_with(key), "{} != {key}", error.message);
    }

    #[test]
    fn jdk_binding_running_old_generation_and_save_start_reservation() {
        let tmp = tempfile::tempdir().unwrap();
        let state = tmp.path();
        let service = Service::open(state, Uuid::new_v4(), false).unwrap();
        let (id, home) = fixture(state);
        let (other, other_home) = fixture(state);
        let created = service.save(config(None, Some(id)), true).unwrap();
        let instance: Uuid = serde_json::from_value(created["instanceId"].clone()).unwrap();
        blocked(service.jdk_guard(Some(id)).unwrap_err(), "[JDK_BOUND]");
        let mut run = {
            let mut inner = service.inner.lock().unwrap();
            let run = Run::starting(&inner.data.instances[&instance].config);
            inner.launching_jdks.insert(instance, id);
            run
        };
        service
            .save(config(Some(instance), Some(other)), true)
            .unwrap();
        blocked(service.jdk_guard(Some(id)).unwrap_err(), "[JDK_IN_USE]");
        {
            let mut inner = service.inner.lock().unwrap();
            inner.launching_jdks.remove(&instance);
            run.state = State::Running;
            service
                .commit(&mut inner, |data| {
                    data.jdk_usage
                        .as_mut()
                        .unwrap()
                        .runs
                        .insert(run.run_id, Some(id));
                    data.update_run(instance, run.clone());
                })
                .unwrap();
        }
        blocked(service.jdk_guard(Some(id)).unwrap_err(), "[JDK_IN_USE]");
        assert!(home.is_dir());
        {
            let mut inner = service.inner.lock().unwrap();
            run.state = State::Exited;
            service.monitor_exit(&mut inner, instance, run.clone(), false);
        }
        blocked(
            service.jdk_guard(Some(id)).unwrap_err(),
            "[JDK_USAGE_UNKNOWN]",
        );
        let recovered = Service::open(state, Uuid::new_v4(), false).unwrap();
        blocked(
            recovered.jdk_guard(Some(id)).unwrap_err(),
            "[JDK_USAGE_UNKNOWN]",
        );
        {
            let mut inner = service.inner.lock().unwrap();
            service.monitor_exit(&mut inner, instance, run, true);
        }
        assert_eq!(
            service.jdk_guard(Some(id)).unwrap(),
            json!({"removed":true,"environmentId":id})
        );
        assert!(!home.exists());
        assert!(other_home.is_dir());
    }

    #[test]
    fn jdk_save_and_uninstall_concurrently_never_publish_a_missing_binding() {
        let tmp = tempfile::tempdir().unwrap();
        let service = Service::open(tmp.path(), Uuid::new_v4(), false).unwrap();
        for _ in 0..12 {
            let (id, home) = fixture(tmp.path());
            let overlap = Barrier::new(2);
            let (saved, removed) = std::thread::scope(|scope| {
                let save = scope.spawn(|| {
                    overlap.wait();
                    service.save(config(None, Some(id)), true)
                });
                overlap.wait();
                let remove = service.jdk_guard(Some(id));
                (save.join().unwrap(), remove)
            });
            match (saved, removed) {
                (Ok(_), Err(e)) => {
                    blocked(e, "[JDK_BOUND]");
                    assert!(home.is_dir());
                }
                (Err(_), Ok(_)) => assert!(!home.exists()),
                other => panic!("{other:?}"),
            }
        }
    }

    #[test]
    fn jdk_manifest_and_install_lock_not_a_plain_path_permission() {
        let tmp = tempfile::tempdir().unwrap();
        let service = Service::open(tmp.path(), Uuid::new_v4(), false).unwrap();
        let (bad_id, bad) = fixture(tmp.path());
        let manifest = bad.join(gsm_java_home::MANIFEST);
        fs::write(manifest, b"{}").unwrap();
        blocked(
            service.jdk_guard(Some(bad_id)).unwrap_err(),
            "[JDK_NOT_MANAGED]",
        );
        assert!(bad.is_dir());
        let (id, valid) = fixture(tmp.path());
        let install = gsm_java_home::read(tmp.path(), id).unwrap();
        let lock = install_lock(&gsm_java_home::root(tmp.path()), &install).unwrap();
        blocked(service.jdk_guard(Some(id)).unwrap_err(), "[JDK_BUSY]");
        drop(lock);
        service.jdk_guard(Some(id)).unwrap();
        assert!(!valid.exists());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_legacy_unknown_waits_verified_host_boot_and_never_follows_links() {
        use std::os::unix::fs::symlink;
        let tmp = tempfile::tempdir().unwrap();
        let (id, home) = fixture(tmp.path());
        let external = tempfile::tempdir().unwrap();
        fs::write(external.path().join("data"), "preserve").unwrap();
        symlink(external.path(), home.join("linked")).unwrap();
        let guard = Service::open(tmp.path(), Uuid::new_v4(), false).unwrap();
        blocked(
            guard.jdk_guard(Some(id)).unwrap_err(),
            "[JDK_USAGE_UNKNOWN]",
        );
        {
            let mut inner = guard.inner.lock().unwrap();
            let reboot = Uuid::new_v4().to_string();
            Usage::recover(&mut inner.data, tmp.path(), Some(&reboot));
        }
        guard.jdk_guard(Some(id)).unwrap();
        assert_eq!(
            fs::read_to_string(external.path().join("data")).unwrap(),
            "preserve"
        );
    }
}
