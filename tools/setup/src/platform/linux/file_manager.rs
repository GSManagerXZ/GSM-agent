use super::file_acl::Peer;
use super::*;
#[path = "file_traversal.rs"]
mod traversal;
use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::time::Duration;

pub(crate) const EXECUTOR: &str = "gsm-file-executor";
// 既有授权未记载载荷版本；只允许经实际握手验证的现行 0.1.0 执行器协议复用。
const REUSABLE_EXECUTOR_VERSION: &str = "0.1.0";
const CONFIG: &str = "/etc/gsm/file-manager";
const PAYLOAD: &str = "/var/lib/gsm-file-manager";
const SOCKETS: &str = "/run/gsm-file-manager";
const UNITS: &str = "/etc/systemd/system";

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Grant {
    socket: PathBuf,
    executor_uid: u32,
    generation: String,
    root: PathBuf,
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Runtime {
    grant: Grant,
    dev: u64,
    ino: u64,
    peer_uid: u32,
    peer_gid: u32,
    run_uid: u32,
    run_gid: u32,
}

#[derive(serde::Deserialize)]
struct Identity {
    #[serde(alias = "nodeId")]
    node_id: String,
}

pub(crate) fn node(state: &Path) -> Result<String> {
    let identity: Identity = crate::state::read(&state.join("node-identity.json"))?
        .context("节点尚未生成身份，请先初始化节点")?;
    simple_id(&identity.node_id)
}

fn simple_id(id: &str) -> Result<String> {
    let simple = id.replace('-', "").to_ascii_lowercase();
    ensure!(
        simple.len() == 32 && simple.bytes().all(|b| b.is_ascii_hexdigit()),
        "节点身份格式错误"
    );
    Ok(simple)
}

fn service_names(id: &str) -> (String, String) {
    (
        format!("gsm-file-manager-{id}.socket"),
        format!("gsm-file-manager-{id}.service"),
    )
}

fn registration(id: &str) -> PathBuf {
    Path::new(CONFIG).join(format!("{id}.json"))
}
fn base(id: &str) -> PathBuf {
    Path::new(PAYLOAD).join(id)
}
fn socket(id: &str) -> PathBuf {
    Path::new(SOCKETS).join(format!("{id}.sock"))
}
fn runtime_path(id: &str) -> PathBuf {
    base(id).join("runtime.json")
}
fn executor(id: &str) -> PathBuf {
    base(id).join("jail").join(EXECUTOR)
}

fn optional_protected(path: &Path) -> Result<bool> {
    if !path.try_exists()?
        && fs::symlink_metadata(path).is_err_and(|e| e.kind() == io::ErrorKind::NotFound)
    {
        return Ok(false);
    }
    controlled_file(path)
}

fn installed(id: &str) -> Result<Option<Runtime>> {
    let path = runtime_path(id);
    if !optional_protected(&path)? {
        return Ok(None);
    }
    let runtime: Runtime = crate::state::read(&path)?.context("授权记录不可读")?;
    ensure!(
        runtime.grant.socket == socket(id)
            && runtime.grant.executor_uid == 0
            && simple_id(&runtime.grant.generation).is_ok(),
        "授权记录与节点不匹配"
    );
    Ok(Some(runtime))
}

pub(crate) fn root_dir(input: &Path, protected: &Path) -> Result<PathBuf> {
    ensure!(input.is_absolute(), "授权目录必须是现有的宿主绝对目录");
    let root = fs::canonicalize(input).context("无法解析授权目录")?;
    let text = root.to_str().context("授权目录必须可无损表示为 UTF-8")?;
    ensure!(!text.chars().any(char::is_control), "授权目录含控制字符");
    ensure!(root.is_dir(), "授权位置不是目录");
    // 包含可信系统文件的祖先和其内部位置都不能作为文件管理根。
    let protected = fs::canonicalize(protected).unwrap_or_else(|_| protected.to_owned());
    for forbidden in [
        Path::new("/etc"),
        Path::new("/usr"),
        Path::new("/bin"),
        Path::new("/sbin"),
        Path::new("/lib"),
        Path::new("/lib64"),
        Path::new("/run"),
        Path::new(PAYLOAD),
        Path::new("/proc"),
        Path::new("/sys"),
        Path::new("/dev"),
        protected.as_path(),
    ] {
        ensure!(
            !forbidden.starts_with(&root) && !root.starts_with(forbidden),
            "授权目录与受保护位置 {} 重叠",
            forbidden.display()
        );
    }
    // BindPaths 分隔符由 systemd 在 token 解码后解析，不能歧义编码。
    ensure!(
        !text.contains(':'),
        "授权目录包含 systemd 绑定路径分隔符冒号"
    );
    Ok(root)
}

#[derive(PartialEq, Eq)]
pub(crate) struct Authorization {
    pub root: PathBuf,
    chain: Vec<(super::file_acl::Object, super::file_acl::Acl)>,
}

impl Authorization {
    pub fn inspect(input: &Path, protected: &Path) -> Result<Self> {
        let root = root_dir(input, protected)?;
        let mut chain = Vec::new();
        for dir in traversal::open_chain(&root)? {
            let acl = dir.snapshot()?;
            chain.push((dir.object, acl));
        }
        Ok(Self { root, chain })
    }
    pub fn check(&self, protected: &Path) -> Result<()> {
        ensure!(
            self == &Self::inspect(&self.root, protected)?,
            "文件授权目录对象、属主或 ACL 已改变；未授权，请重新核对"
        );
        Ok(())
    }

    pub fn apply(&self, id: &str, peer: (u32, u32), protected: &Path) -> Result<()> {
        configure_with_groups(id, Some(&self.root), peer, protected, false, Some(self))
    }
}

fn check_reusable_build(version: &str, same_digest: bool) -> Result<()> {
    ensure!(
        same_digest || version == REUSABLE_EXECUTOR_VERSION,
        "当前文件授权不能复用此执行器版本 {version}；未更换执行器或修改授权，请先只更新其他组件"
    );
    Ok(())
}

pub(crate) fn retain_active_executor(
    id: &str,
    version: &str,
    digest: &str,
    peer: (u32, u32),
) -> Result<bool> {
    let Some(runtime) = installed(id)? else {
        return Ok(false);
    };
    let path = executor(id);
    ensure!(
        controlled_file(&path)?,
        "已有文件授权，但可信执行器缺失；未修改授权"
    );
    let same_digest = crate::state::verify_digest(&path, digest).is_ok();
    check_reusable_build(version, same_digest)?;
    ensure!(
        (runtime.peer_uid, runtime.peer_gid) == peer && root(id)?.is_some(),
        "已有文件授权的节点身份或登记不一致；请从“更新运行环境”检查文件授权"
    );
    let meta = fs::symlink_metadata(&runtime.grant.root).context("现有授权根不可访问")?;
    ensure!(
        meta.is_dir() && (meta.dev(), meta.ino()) == (runtime.dev, runtime.ino),
        "现有授权根身份已变化；未修改授权"
    );
    probe(&runtime).context("未能核验现有文件执行器；未修改授权")?;
    Ok(true)
}

pub(crate) fn publish_executor(id: &str, source: &Path, digest: &str) -> Result<()> {
    create_dir(Path::new(PAYLOAD), 0o755)?;
    create_dir(&base(id), 0o755)?;
    let jail = base(id).join("jail");
    create_dir(&jail, 0o755)?;
    create_dir(&jail.join("data"), 0o755)?;
    let path = executor(id);
    let present = controlled_file(&path)?;
    if present && crate::state::verify_digest(&path, digest).is_ok() {
        return Ok(());
    }
    ensure!(
        installed(id)?.is_none(),
        "已有活动授权，不能直接替换受信执行器；未修改授权"
    );
    crate::state::publish_binary(source, &path, digest, present)
}

/// 组合维护始终核对同一个受保护授权，不能新授权、换根或接管自配进程。
pub(crate) fn bound_build(
    id: &str,
    peer: (u32, u32),
    require_ready: bool,
) -> Result<(String, String)> {
    require_admin()?;
    let runtime = installed(id)?.context("节点尚未获得受管文件授权")?;
    ensures_bound(id, peer, &runtime)?;
    let path = executor(id);
    ensure!(controlled_file(&path)?, "原受管文件执行器缺失");
    if require_ready {
        verify_units(id, &runtime)?;
        let (socket, _) = service_names(id);
        ensure!(
            super::runner::properties(&socket)?
                .get("ActiveState")
                .is_some_and(|s| s == "active"),
            "既有文件执行器未在监听"
        );
        probe(&runtime)?;
    }
    Ok((crate::state::file_digest(&path)?, runtime.grant.generation))
}

fn ensures_bound(id: &str, peer: (u32, u32), runtime: &Runtime) -> Result<()> {
    ensure!(
        (runtime.peer_uid, runtime.peer_gid) == peer && root(id)?.is_some(),
        "授权登记与当前节点不匹配"
    );
    let filesystem = fs::symlink_metadata(&runtime.grant.root)?;
    ensure!(
        filesystem.is_dir() && (filesystem.dev(), filesystem.ino()) == (runtime.dev, runtime.ino),
        "原授权目录身份已变化，未更换执行器"
    );
    Ok(())
}

pub(crate) fn plan_offline_executor(
    id: &str,
    peer: (u32, u32),
    candidate: &str,
) -> Result<Option<crate::state::ExecutorSwitch>> {
    if installed(id)?.is_none() {
        return Ok(None);
    }
    let (original, generation) = bound_build(id, peer, false)?;
    if original == candidate {
        return Ok(None);
    }
    let (socket, _) = service_names(id);
    let listening = super::runner::properties(&socket)?
        .get("ActiveState")
        .is_some_and(|value| value == "active");
    Ok(Some(crate::state::ExecutorSwitch {
        node: id.into(),
        generation,
        original,
        candidate: candidate.into(),
        listening,
    }))
}

pub(crate) fn switch_offline_executor(
    switch: &crate::state::ExecutorSwitch,
    peer: (u32, u32),
    source: &Path,
    restoring: bool,
) -> Result<()> {
    let (current, generation) = bound_build(&switch.node, peer, false)?;
    ensure!(
        generation == switch.generation
            && (current == switch.original || restoring && current == switch.candidate),
        "文件执行器或原授权代次发生变化，未改写授权或载荷"
    );
    let target = if restoring {
        &switch.original
    } else {
        &switch.candidate
    };
    replace_bundle_executor(
        &switch.node,
        peer,
        &switch.generation,
        &current,
        source,
        target,
        !restoring,
    )?;
    if !switch.listening {
        set_running(&switch.node, peer, false)?;
    }
    Ok(())
}

pub(crate) fn backup_bound_build(id: &str, backup: &Path, original: &str) -> Result<()> {
    let source = executor(id);
    ensure!(controlled_file(&source)?, "原受管文件执行器缺失");
    crate::state::publish_binary(&source, backup, original, false)?;
    fs::File::open(backup.parent().context("备份目录无效")?)?.sync_all()?;
    Ok(())
}

pub(crate) fn replace_bundle_executor(
    id: &str,
    peer: (u32, u32),
    generation: &str,
    expected: &str,
    source: &Path,
    digest: &str,
    candidate: bool,
) -> Result<()> {
    let current = bound_build(id, peer, false)?;
    ensure!(
        current.0 == expected && current.1 == generation,
        "执行器或授权代次已改变，拒绝覆盖"
    );
    if expected != digest {
        crate::state::verify_digest(source, digest)?;
        set_running(id, peer, false)?;
        let dest = executor(id);
        crate::state::publish_binary(source, &dest, digest, true)?;
        fs::File::open(dest.parent().context("执行器目录无效")?)?.sync_all()?;
    }
    set_running(id, peer, true)?;
    let runtime = installed(id)?.context("文件授权消失")?;
    if candidate {
        probe_bundle_features(&runtime)
    } else {
        probe(&runtime)
    }
}

pub(crate) fn verify_bundle_executor_features(id: &str, peer: (u32, u32)) -> Result<()> {
    let runtime = installed(id)?.context("文件组合授权消失")?;
    ensures_bound(id, peer, &runtime)?;
    verify_units(id, &runtime)?;
    probe_bundle_features(&runtime)
}

/// 在统一安装入口替换执行器，但保留已核对的授权根、账号、运行单元和代次。
pub(crate) fn update_bound_executor(
    id: &str,
    peer: (u32, u32),
    source: &Path,
    digest: &str,
) -> Result<()> {
    use sha2::{Digest, Sha256};
    require_admin()?;
    crate::state::verify_digest(source, digest)?;
    let runtime = installed(id)?.context("请先设置文件授权，再更新现有执行器")?;
    ensures_bound(id, peer, &runtime)?;
    let dest = executor(id);
    ensure!(controlled_file(&dest)?, "现有受信执行器缺失");
    let (socket_name, _) = service_names(id);
    let was_active = super::runner::properties(&socket_name)?
        .get("ActiveState")
        .is_some_and(|s| s == "active");
    let mut backup = tempfile::NamedTempFile::new_in(dest.parent().context("执行器目录无效")?)?;
    std::io::copy(&mut fs::File::open(&dest)?, backup.as_file_mut())?;
    backup.as_file().sync_all()?;
    let mut hash = Sha256::new();
    std::io::copy(&mut fs::File::open(backup.path())?, &mut hash)?;
    let original = format!("{:x}", hash.finalize());
    crate::state::verify_digest(&dest, &original)?;
    set_running(id, peer, false)?;
    let applied = (|| -> Result<()> {
        crate::state::publish_binary(source, &dest, digest, true)?;
        set_running(id, peer, true)?;
        probe_features(&runtime, true)?;
        if !was_active {
            set_running(id, peer, false)?;
        }
        Ok(())
    })();
    if let Err(error) = applied {
        let restored = (|| -> Result<()> {
            set_running(id, peer, false)?;
            crate::state::publish_binary(backup.path(), &dest, &original, true)?;
            if was_active {
                set_running(id, peer, true)?;
                probe(&runtime)?;
            }
            Ok(())
        })();
        if let Err(restore) = restored {
            let backup_path = backup
                .into_temp_path()
                .keep()
                .context("执行器回退失败且旧载荷备份无法保留")?;
            return Err(error).context(format!(
                "执行器未验收；恢复失败：{restore:#}；旧载荷备份：{}",
                backup_path.display()
            ));
        }
        return Err(error).context("执行器更新未通过校验，已恢复原执行器和监听状态");
    }
    Ok(())
}

pub(crate) fn root(id: &str) -> Result<Option<PathBuf>> {
    let Some(runtime) = installed(id)? else {
        return Ok(None);
    };
    if !optional_protected(&registration(id))? {
        return Ok(None);
    }
    let advertised: Grant = crate::state::read(&registration(id))?.context("授权登记不可读")?;
    ensure!(
        advertised.generation == runtime.grant.generation
            && advertised.root == runtime.grant.root
            && advertised.socket == runtime.grant.socket
            && advertised.executor_uid == 0,
        "授权登记与运行环境不一致"
    );
    Ok(Some(runtime.grant.root))
}

fn file_content(path: &Path, content: &[u8], mode: u32) -> Result<()> {
    controlled_file(path)?;
    let mut temporary =
        tempfile::NamedTempFile::new_in(path.parent().context("缺少系统登记目录")?)?;
    temporary.write_all(content)?;
    temporary
        .as_file()
        .set_permissions(fs::Permissions::from_mode(mode))?;
    temporary.as_file().sync_all()?;
    temporary.persist(path)?;
    fs::File::open(path.parent().unwrap())?.sync_all()?;
    Ok(())
}

fn remove(path: &Path) -> Result<()> {
    if optional_protected(path)? {
        fs::remove_file(path)?;
        fs::File::open(path.parent().unwrap())?.sync_all()?;
    }
    Ok(())
}

fn generation() -> Result<String> {
    let uuid = fs::read_to_string("/proc/sys/kernel/random/uuid")?;
    let id = uuid.trim();
    simple_id(id)?;
    Ok(id.into())
}

fn staging(generation: &str) -> String {
    format!(".gsm-file-staging-{}", generation.replace('-', ""))
}

fn create_staging(runtime: &Runtime) -> Result<()> {
    let root = &runtime.grant.root;
    let directory = super::file_acl::Directory::open(root)?;
    ensure!(
        (directory.object.dev, directory.object.ino) == (runtime.dev, runtime.ino),
        "暂存目录所在的授权根 {} 已变化，未写入",
        root.display()
    );
    let fd = directory.as_raw_fd();
    let name = std::ffi::CString::new(staging(&runtime.grant.generation))?;
    ensure!(
        unsafe { libc::mkdirat(fd, name.as_ptr(), 0o700) } == 0,
        "无法建立本授权的私有暂存目录：{}",
        io::Error::last_os_error()
    );
    // 只操作无链接的新目录句柄；不会对目录树中的现有对象改权。
    let child = unsafe {
        libc::openat(
            fd,
            name.as_ptr(),
            libc::O_NOFOLLOW | libc::O_DIRECTORY | libc::O_CLOEXEC | libc::O_RDONLY,
        )
    };
    if child < 0 {
        return Err(io::Error::last_os_error().into());
    }
    use std::os::fd::FromRawFd;
    let child = unsafe { fs::File::from_raw_fd(child) };
    let m = child.metadata()?;
    ensure!(
        m.uid() == 0 && m.dev() == runtime.dev && m.mode() & 0o777 == 0o700,
        "私有暂存目录身份异常"
    );
    ensure!(
        unsafe { libc::fchown(child.as_raw_fd(), runtime.run_uid, runtime.run_gid) } == 0,
        "无法设置私有暂存目录属主：{}",
        io::Error::last_os_error()
    );
    Ok(())
}

fn render(id: &str, runtime: &Runtime) -> (String, String) {
    let (sock, _) = service_names(id);
    // systemd 先按未加引号的冒号拆分源、目标与选项；只引用源路径。
    let bind = format!(
        "{}:/data:rbind",
        quote_systemd(runtime.grant.root.as_os_str())
    );
    let jail = base(id).join("jail");
    let staging = staging(&runtime.grant.generation);
    let socket = format!(
        "# GSM file manager {id}\n[Socket]\nListenStream={}\nSocketUser=root\nSocketGroup={}\nSocketMode=0660\nDirectoryMode=0755\nRemoveOnStop=yes\n[Install]\nWantedBy=sockets.target\n",
        runtime.grant.socket.display(),
        runtime.peer_gid
    );
    // 系统单元默认从 root 启动；显式 User=root 会在 systemd 255 剥掉执行器启动降权所需的 SETUID。
    let service = format!(
        "# GSM file manager {id}\n[Unit]\nAfter={sock}\n[Service]\nType=simple\nRootDirectory={}\nBindPaths={}\nMountFlags=private\nInaccessiblePaths=-/proc -/sys -/dev\nNoNewPrivileges=yes\nCapabilityBoundingSet=CAP_SYS_ADMIN CAP_SETUID CAP_SETGID CAP_SETPCAP CAP_DAC_OVERRIDE CAP_CHOWN CAP_FOWNER\nRestrictAddressFamilies=AF_UNIX\nRestrictNamespaces=mnt\nLimitCORE=0\nTimeoutStopSec=60s\nExecStart=:/gsm-file-executor --root /data --root-dev {} --root-ino {} --generation {} --peer-uid {} --staging {} --run-uid {} --run-gid {}\n",
        jail.display(),
        bind,
        runtime.dev,
        runtime.ino,
        runtime.grant.generation,
        runtime.peer_uid,
        staging,
        runtime.run_uid,
        runtime.run_gid
    );
    (socket, service)
}

fn stop(id: &str) -> Result<()> {
    let (sock, svc) = service_names(id);
    remove(&registration(id))?;
    systemctl(&["stop", &sock, &svc])?;
    systemctl(&["disable", &sock])?;
    Ok(())
}

pub(crate) fn set_running(id: &str, peer: (u32, u32), running: bool) -> Result<()> {
    require_admin()?;
    let Some(runtime) = installed(id)? else {
        return Ok(());
    };
    ensure!(
        (runtime.peer_uid, runtime.peer_gid) == peer && root(id)?.is_some(),
        "文件执行器授权与当前节点不匹配或不完整"
    );
    verify_units(id, &runtime)?;
    let (socket, service) = service_names(id);
    if running {
        systemctl(&["start", "--", &socket])?;
        let info = super::runner::properties(&socket)?;
        ensure!(
            info.get("ActiveState")
                .is_some_and(|state| state == "active"),
            "文件执行器 socket 未进入监听状态"
        );
    } else {
        systemctl(&["stop", "--", &socket, &service])?;
        for name in [&socket, &service] {
            let info = super::runner::properties(name)?;
            ensure!(
                info.get("ActiveState")
                    .is_some_and(|state| matches!(state.as_str(), "inactive" | "failed"))
                    && info.get("MainPID").is_none_or(|pid| pid == "0")
                    && info
                        .get("Job")
                        .is_none_or(|job| job.is_empty() || job == "0"),
                "未确认文件执行器单元停止：{name}"
            );
        }
    }
    Ok(())
}

fn verify_units(id: &str, runtime: &Runtime) -> Result<()> {
    let (socket, service) = service_names(id);
    let (socket_unit, service_unit) = render(id, runtime);
    for (name, expected) in [(socket, socket_unit), (service, service_unit)] {
        let path = Path::new(UNITS).join(&name);
        ensure!(
            controlled_file(&path)? && fs::read_to_string(&path)? == expected,
            "文件执行器单元缺失或被外部修改：{name}"
        );
        super::runner::verify_loaded(&name, &path)?;
    }
    Ok(())
}

fn publish(id: &str, runtime: &Runtime) -> Result<()> {
    let (sock, svc) = service_names(id);
    let (socket_unit, service_unit) = render(id, runtime);
    let units = Path::new(UNITS);
    file_content(&units.join(&sock), socket_unit.as_bytes(), 0o644)?;
    file_content(&units.join(&svc), service_unit.as_bytes(), 0o644)?;
    file_content(&runtime_path(id), &serde_json::to_vec(runtime)?, 0o600)?;
    systemctl(&["daemon-reload"])?;
    systemctl(&["enable", "--now", &sock])?;
    probe(runtime).context("文件执行器未通过实际 IPC 与代次检查")?;
    file_content(
        &registration(id),
        &serde_json::to_vec(&runtime.grant)?,
        0o644,
    )
}

fn probe(runtime: &Runtime) -> Result<()> {
    probe_features(runtime, false)
}

fn probe_features(runtime: &Runtime, binding: bool) -> Result<()> {
    probe_protocol(runtime, binding, false)
}

fn probe_bundle_features(runtime: &Runtime) -> Result<()> {
    probe_protocol(runtime, true, true)
}

fn probe_protocol(runtime: &Runtime, binding: bool, instance: bool) -> Result<()> {
    // 子进程以真实节点 UID/GID 发同一探针，父进程不改变账号或组。
    let pid = unsafe { libc::fork() };
    ensure!(
        pid >= 0,
        "无法启动执行器就绪探针：{}",
        io::Error::last_os_error()
    );
    if pid == 0 {
        let result = (|| -> Result<()> {
            ensure!(
                unsafe { libc::setgroups(0, std::ptr::null()) } == 0
                    && unsafe { libc::setgid(runtime.peer_gid) } == 0
                    && unsafe { libc::setuid(runtime.peer_uid) } == 0,
                "不能切换到节点身份"
            );
            let mut stream = UnixStream::connect(&runtime.grant.socket)?;
            let mut credentials: libc::ucred = unsafe { std::mem::zeroed() };
            let mut len = std::mem::size_of_val(&credentials) as libc::socklen_t;
            ensure!(
                unsafe {
                    libc::getsockopt(
                        stream.as_raw_fd(),
                        libc::SOL_SOCKET,
                        libc::SO_PEERCRED,
                        (&mut credentials as *mut libc::ucred).cast(),
                        &mut len,
                    )
                } == 0
                    && credentials.uid == 0,
                "未连接到 root 系统 socket"
            );
            stream.set_read_timeout(Some(Duration::from_secs(3)))?;
            stream.set_write_timeout(Some(Duration::from_secs(3)))?;
            let mut check = |request: &[u8], want: &str| -> Result<()> {
                stream.write_all(&(request.len() as u32).to_be_bytes())?;
                stream.write_all(request)?;
                let mut header = [0u8; 4];
                stream.read_exact(&mut header)?;
                let size = u32::from_be_bytes(header) as usize;
                ensure!((1..=4096).contains(&size), "执行器探针回执大小异常");
                let mut body = vec![0; size];
                stream.read_exact(&mut body)?;
                let value: serde_json::Value = serde_json::from_slice(&body)?;
                ensure!(
                    value.get("Ok").and_then(|value| value.as_str()) == Some(want),
                    "执行器未确认所需授权代次或协议版本"
                );
                Ok(())
            };
            check(br#"{"Generation":{}}"#, &runtime.grant.generation)?;
            if binding {
                let request = serde_json::to_vec(&serde_json::json!({
                    "generation":runtime.grant.generation,"request":{"DirectoryBindingVersion":{}}
                }))?;
                check(&request, "1")?;
            }
            if instance {
                let request = serde_json::to_vec(&serde_json::json!({
                    "generation":runtime.grant.generation,"request":{"InstanceVersion":{}}
                }))?;
                check(&request, "1")?;
            }
            Ok(())
        })();
        if let Err(ref error) = result {
            eprintln!("文件执行器探针：{error:#}");
        }
        unsafe { libc::_exit(if result.is_ok() { 0 } else { 1 }) };
    }
    let mut status = 0;
    loop {
        if unsafe { libc::waitpid(pid, &mut status, 0) } == pid {
            break;
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error.into());
        }
    }
    ensure!(
        libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 0,
        "文件执行器不可用；请检查相应 systemd 单元日志"
    );
    Ok(())
}

fn cleanup_units(id: &str) -> Result<()> {
    let (socket, service) = service_names(id);
    remove(&Path::new(UNITS).join(socket))?;
    remove(&Path::new(UNITS).join(service))?;
    systemctl(&["daemon-reload"])?;
    remove(&runtime_path(id))
}

pub(crate) fn repair(id: &str, peer: (u32, u32), protected: &Path) -> Result<()> {
    require_admin()?;
    traversal::recover()?;
    let path = root(id)?.context("没有可修复的文件授权；请先设置授权根")?;
    ensure!(
        root_dir(&path, protected)? == path,
        "已登记授权根经过链接，不修改 ACL；请核对授权后重试"
    );
    let runtime = installed(id)?.context("文件执行器授权记录缺失")?;
    let credentials = traversal_peer(peer, protected, false)?;
    traversal::reconcile(
        id,
        Some(&runtime),
        Some((&runtime, &credentials)),
        || Ok(()),
    )
}

pub(crate) fn configure(
    id: &str,
    root: Option<&Path>,
    peer: (u32, u32),
    protected: &Path,
) -> Result<()> {
    configure_with_groups(id, root, peer, protected, false, None)
}

fn configure_with_groups(
    id: &str,
    requested_root: Option<&Path>,
    peer: (u32, u32),
    protected: &Path,
    development: bool,
    approval: Option<&Authorization>,
) -> Result<()> {
    require_admin()?;
    traversal::recover()?;
    let old = installed(id)?;
    if old.is_none() && requested_root.is_none() {
        return traversal::reconcile(id, None, None, || Ok(()));
    }
    let (sock, svc) = service_names(id);
    if let Some(previous) = &old {
        let (sock_unit, svc_unit) = render(id, previous);
        for (name, expected) in [(&sock, sock_unit), (&svc, svc_unit)] {
            let path = Path::new(UNITS).join(name);
            if controlled_file(&path)? {
                ensure!(
                    fs::read_to_string(&path)? == expected,
                    "拒绝替换已被外部修改的单元 {name}"
                );
            }
        }
    } else {
        ensure!(
            !controlled_file(&Path::new(UNITS).join(&sock))?
                && !controlled_file(&Path::new(UNITS).join(&svc))?
                && !optional_protected(&registration(id))?,
            "发现未归属的同名文件执行器登记"
        );
    }
    let credentials = requested_root
        .map(|_| traversal_peer(peer, protected, development))
        .transpose()?;
    let next = if let Some(path) = requested_root {
        let path = root_dir(path, protected)?;
        let m = fs::metadata(&path)?;
        if let Some(approval) = approval {
            approval.check(protected)?;
            ensure!(
                approval.root == path
                    && approval
                        .chain
                        .last()
                        .is_some_and(|(object, _)| (object.dev, object.ino) == (m.dev(), m.ino())),
                "授权根与已确认的目录对象不符，请重新核对"
            );
        }
        if let Some(previous) = old.as_ref().filter(|old| old.grant.root == path) {
            ensure!(
                (previous.dev, previous.ino) == (m.dev(), m.ino())
                    && (previous.peer_uid, previous.peer_gid) == peer,
                "原授权根对象或服务账号已变化，拒绝把旧授权转给新对象；请核对授权后重试"
            );
            if root(id)?.is_some() {
                return traversal::reconcile(
                    id,
                    Some(previous),
                    Some((previous, credentials.as_ref().unwrap())),
                    || Ok(()),
                );
            }
        }
        ensure!(
            controlled_file(&executor(id))?,
            "缺少可信文件执行器；请从含文件管理的同目录发行包补装"
        );
        create_dir(Path::new("/etc/gsm"), 0o755)?;
        create_dir(Path::new(CONFIG), 0o755)?;
        create_dir(Path::new(SOCKETS), 0o755)?;
        let (run_uid, run_gid) = system_account("_gsm_file", "/nonexistent/gsm-file", true)?;
        ensure!(
            run_uid != peer.0 && run_gid != peer.1,
            "文件执行器必须使用独立账号"
        );
        let generation = generation()?;
        Some(Runtime {
            grant: Grant {
                socket: socket(id),
                executor_uid: 0,
                generation,
                root: path,
            },
            dev: m.dev(),
            ino: m.ino(),
            peer_uid: peer.0,
            peer_gid: peer.1,
            run_uid,
            run_gid,
        })
    } else {
        None
    };
    traversal::reconcile(
        id,
        old.as_ref(),
        next.as_ref().zip(credentials.as_ref()),
        || {
            if let Some(next) = &next {
                create_staging(next)?;
            }
            let result = (|| -> Result<()> {
                if old.is_some() {
                    stop(id).context("未确认原文件执行器停止")?;
                }
                match &next {
                    Some(next) => publish(id, next),
                    None => cleanup_units(id),
                }
            })();
            if let Err(error) = result {
                let restore = (|| -> Result<()> {
                    if next.is_some() {
                        stop(id)?;
                    }
                    if let Some(old) = &old {
                        publish(id, old)
                    } else {
                        cleanup_units(id)
                    }
                })();
                return match restore {
                    Ok(()) => Err(error).context("授权变更未应用，已恢复原授权登记"),
                    Err(restore) => {
                        Err(error).context(format!("授权登记恢复失败：{restore:#}；请核对后重试"))
                    }
                };
            }
            Ok(())
        },
    )
}

fn traversal_peer(peer: (u32, u32), protected: &Path, development: bool) -> Result<Peer> {
    let (uid, gid) = peer;
    ensure!(uid != 0 && gid != 0, "必须以普通节点身份使用文件执行器");
    let name = if development {
        uid.to_string()
    } else {
        USER.to_owned()
    };
    let account_groups = || -> Result<Vec<u32>> {
        let output = checked("id", &["-G", "--", &name])?;
        groups(&String::from_utf8(output.stdout)?)
    };
    let supplementary = if development {
        account_groups()?
    } else {
        // 锚点只固定安装根；监听与传输以当前受管单元的登记为准。
        let anchor = anchor()?.context("缺少 Agent 安装登记，无法核对目录遍历身份")?;
        let service = unit_registration(Some(&anchor))?
            .context("缺少受管 Agent systemd 单元，无法核对目录遍历身份")?;
        ensure!(
            service.root() == protected && account(false)? == peer,
            "Agent 服务登记或账号已变化"
        );
        let active_pid = match owned(&service)?.context("无法核对已登记的 Agent 服务")? {
            Status::Running { pid } => Some(pid),
            Status::Stopped | Status::Failed(_) => None,
            _ => bail!("Agent 服务正在切换状态，未修改目录权限；请稍后重试"),
        };
        if let Some(pid) = active_pid {
            let status = fs::read_to_string(format!("/proc/{pid}/status"))
                .context("无法读取实际 Agent 服务进程凭据，请重试")?;
            let field = |key| {
                status
                    .lines()
                    .find_map(|line| line.strip_prefix(key))
                    .context("Agent 进程凭据不完整")
            };
            ensure!(
                groups(field("Uid:")?)? == [uid; 4] && groups(field("Gid:")?)? == [gid; 4],
                "实际 Agent 服务 UID/GID 与登记不一致"
            );
            groups(field("Groups:")?)?
        } else {
            let mut supplement = account_groups()?;
            if registered_docker(&service)? {
                supplement.push(
                    super::runtime::docker_gid()?
                        .context("已配置的 Docker 组不存在，无法核对 Agent 服务身份")?,
                );
            }
            supplement
        }
    };
    Ok(Peer {
        uid,
        gid,
        supplementary,
    })
}

fn groups(text: &str) -> Result<Vec<u32>> {
    text.split_whitespace()
        .map(|value| {
            value
                .parse()
                .context("无法解析 Agent 服务 UID/GID 或组列表")
        })
        .collect()
}

pub(crate) fn service_peer() -> Result<(u32, u32)> {
    account(false)
}

pub(crate) fn uninstall(id: &str) -> Result<()> {
    configure(id, None, (0, 0), Path::new(PAYLOAD))?;
    let path = executor(id);
    if optional_protected(&path)? {
        remove(&path)?;
    }
    // systemd 可能已在 jail 下建立挂载占位目录。只尝试移除我们创建的空目录，不递归清理。
    let jail = path.parent().unwrap();
    for dir in [jail.join("data"), jail.to_owned(), base(id)] {
        match fs::remove_dir(&dir) {
            Ok(()) => (),
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::DirectoryNotEmpty
                ) =>
            {
                ()
            }
            Err(error) => {
                return Err(error).with_context(|| format!("无法清理空目录 {}", dir.display()));
            }
        }
    }
    Ok(())
}

pub(crate) fn development(source: &Path, args: &[std::ffi::OsString]) -> Result<()> {
    let action = match args {
        [action, _, _]
            if matches!(
                action.to_str(),
                Some("--dev-file-revoke" | "--dev-file-pause" | "--dev-file-resume")
            ) =>
        {
            action.to_str().unwrap()
        }
        [action, _, _, _] if action == "--dev-file-grant" => "--dev-file-grant",
        _ => bail!("未知开发授权参数"),
    };
    let state = Path::new(&args[1]);
    ensure!(state.is_absolute(), "开发节点状态目录必须是绝对路径");
    let uid: u32 = std::env::var("SUDO_UID")
        .context("须从普通用户开发菜单发起授权")?
        .parse()?;
    let gid: u32 = std::env::var("SUDO_GID")
        .context("缺少开发节点登录组")?
        .parse()?;
    ensure!(uid != 0 && gid != 0, "不支持为 root 开发节点授权");
    let meta = fs::symlink_metadata(state)?;
    ensure!(
        meta.is_dir() && meta.uid() == uid && meta.mode() & 0o077 == 0,
        "开发状态目录必须由开发用户独占"
    );
    let id = simple_id(args[2].to_str().context("节点身份无效")?)?;
    // 自解包的根目录对普通用户不可遍历；在已载入的进程中降权核对身份。
    verify_development_node(state, &id, uid, gid)?;
    let _lock = installation_lock()?;
    if let Some(service) = anchor()? {
        ensure!(
            !node(&service.state()).is_ok_and(|formal| formal == id),
            "不能通过开发入口修改正式节点授权"
        );
    }
    if let Some(old) = installed(&id)? {
        ensure!(
            (old.peer_uid, old.peer_gid) == (uid, gid),
            "此节点授权由其他运行身份维护"
        );
    }
    if matches!(action, "--dev-file-grant" | "--dev-file-revoke") {
        crate::archive::policy::require_plugin_mode(&state.canonicalize()?)?;
    }
    match action {
        "--dev-file-pause" => return set_running(&id, (uid, gid), false),
        "--dev-file-resume" => return set_running(&id, (uid, gid), true),
        "--dev-file-revoke" => {
            uninstall(&id)?;
            println!("开发节点文件授权已撤销；业务数据保留。");
            return Ok(());
        }
        _ => (),
    }
    // 开发封包只使用同一次构建生成的固定文件，不从同目录多个候选中猜测。
    let archive = crate::archive::Package::open_verified_for(
        &source.join("gsm-agent-linux-x86_64.tar.gz"),
        "linux",
        "x86_64",
        &[crate::archive::build_public_key()?],
    )
    .context("此开发入口对应的 Linux 文件执行器未通过受信发行者签名核验")?;
    archive.verify_payloads()?;
    let component = archive
        .manifest()
        .components
        .iter()
        .find(|c| c.id == EXECUTOR)
        .context("开发候选包没有 Linux 文件执行器")?;
    let stage = archive.stage(&[EXECUTOR])?;
    let protected = state
        .parent()
        .and_then(Path::parent)
        .context("开发工作区路径无效")?;
    let root = root_dir(Path::new(&args[3]), protected)?;
    if let Some(service) = anchor()? {
        root_dir(&root, service.root())?;
    }
    publish_executor(
        &id,
        &stage.path().join(&component.path),
        &component.files[0].sha256,
    )?;
    configure_with_groups(&id, Some(&root), (uid, gid), protected, true, None)?;
    println!("开发节点文件授权已生效。");
    Ok(())
}

fn verify_development_node(state: &Path, id: &str, uid: u32, gid: u32) -> Result<()> {
    let pid = unsafe { libc::fork() };
    ensure!(pid >= 0, "无法启动开发身份探针");
    if pid == 0 {
        let ok = unsafe {
            libc::setgroups(0, std::ptr::null()) == 0
                && libc::setgid(gid) == 0
                && libc::setuid(uid) == 0
        } && node(state).is_ok_and(|node| node == id);
        unsafe { libc::_exit(if ok { 0 } else { 1 }) };
    }
    let mut status = 0;
    ensure!(
        unsafe { libc::waitpid(pid, &mut status, 0) } == pid
            && libc::WIFEXITED(status)
            && libc::WEXITSTATUS(status) == 0,
        "无法以开发运行身份核对节点 UUID"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retained_build_allows_current_protocol_but_not_an_unknown_replacement() -> Result<()> {
        check_reusable_build(REUSABLE_EXECUTOR_VERSION, false)?;
        check_reusable_build("99.0.0", true)?;
        assert!(check_reusable_build("99.0.0", false).is_err());
        Ok(())
    }

    #[test]
    fn normalizes_id_and_rejects_invalid_id() -> Result<()> {
        assert_eq!(
            simple_id("ABCDEF00-1234-5678-ABCD-ABCDEF012345")?,
            "abcdef0012345678abcdabcdef012345"
        );
        assert!(simple_id("../not-a-node").is_err());
        Ok(())
    }

    #[test]
    fn bind_paths_quotes_source_only() {
        let id = "abcdef0012345678abcdabcdef012345";
        let config = Runtime {
            grant: Grant {
                socket: socket(id),
                executor_uid: 0,
                generation: "abcdef00-1234-5678-abcd-abcdef012345".into(),
                root: "/srv/game data 10%".into(),
            },
            dev: 17,
            ino: 18,
            peer_uid: 998,
            peer_gid: 998,
            run_uid: 997,
            run_gid: 997,
        };
        let (_, service) = render(id, &config);
        assert!(
            !service
                .lines()
                .any(|line| line.starts_with("User=") || line.starts_with("Group="))
        );
        assert!(
            service
                .lines()
                .any(|line| line.starts_with("CapabilityBoundingSet=")
                    && line.split_whitespace().any(|cap| cap == "CAP_SETUID"))
        );
        assert!(
            service
                .lines()
                .any(|line| line == r#"BindPaths="/srv/game\x20data\x2010%%":/data:rbind"#)
        );
    }

    #[test]
    fn permits_data_sibling_and_rejects_overlapping_program_root() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let install = temp.path().join("program");
        let data = temp.path().join("game data");
        fs::create_dir(&install)?;
        fs::create_dir(&data)?;
        assert_eq!(root_dir(&data, &install)?, data);
        let approval = Authorization::inspect(&data, &install)?;
        approval.check(&install)?;
        fs::rename(&data, temp.path().join("previous"))?;
        fs::create_dir(&data)?;
        assert!(approval.check(&install).is_err());
        assert!(root_dir(temp.path(), &install).is_err());
        assert!(root_dir(Path::new("/"), &install).is_err());
        assert!(root_dir(Path::new("/etc"), &install).is_err());
        Ok(())
    }
}
