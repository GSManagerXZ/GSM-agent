use super::{
    root::{PreparedCloneCommit, PreparedFile, Root, StagedDirectory, StagedFile},
    wire::*,
};
use crate::{CHUNK_SIZE, changed, denied, invalid, relative_components};
use std::{
    collections::BTreeMap,
    fs::File,
    io,
    os::{
        fd::{AsRawFd, FromRawFd},
        unix::{
            fs::{FileExt, MetadataExt},
            net::{UnixListener, UnixStream},
        },
    },
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread,
};

static STOPPING: AtomicBool = AtomicBool::new(false);
extern "C" fn stop(_: libc::c_int) {
    STOPPING.store(true, Ordering::Relaxed);
}

pub fn executor_main() -> io::Result<()> {
    run(std::env::args().skip(1))
}

fn run(mut args: impl Iterator<Item = String>) -> io::Result<()> {
    let mut options = BTreeMap::new();
    while let Some(key) = args.next() {
        let value = args
            .next()
            .ok_or_else(|| invalid("missing startup argument value"))?;
        if options.insert(key, value).is_some() {
            return Err(invalid("duplicate startup argument"));
        }
    }
    let arg = |key: &str| {
        options
            .get(key)
            .map(String::as_str)
            .ok_or_else(|| invalid("missing required startup argument"))
    };
    let number = |key| -> io::Result<u64> {
        arg(key)?
            .parse()
            .map_err(|_| invalid("invalid numeric startup argument"))
    };
    let identity = |key| -> io::Result<u32> {
        number(key)?
            .try_into()
            .map_err(|_| invalid("invalid account identity"))
    };
    let container = options.get("--container-node");
    if options.len() != 8 + usize::from(container.is_some()) || arg("--root")? != "/data" {
        return Err(invalid("executor requires the dedicated /data mount"));
    }
    let generation = arg("--generation")?.to_string();
    let id = uuid::Uuid::parse_str(&generation).map_err(|_| invalid("invalid generation"))?;
    let staging = arg("--staging")?.to_string();
    if staging != format!(".gsm-file-staging-{}", id.simple()) {
        return Err(invalid("invalid generation staging name"));
    }
    let uid = identity("--run-uid")?;
    let gid = identity("--run-gid")?;
    let peer = identity("--peer-uid")?;
    if uid == 0 || gid == 0 || peer == uid {
        return Err(denied("invalid executor and caller account separation"));
    }
    let dev = number("--root-dev")?;
    let ino = number("--root-ino")?;
    let (listener, root) = if let Some(node) = container {
        container_root(node, peer, dev, ino)?
    } else {
        let listener = inherited_listener()?;
        privatize_mounts()?;
        let root = configure_mount(dev, ino)?;
        seal_system_views()?;
        (listener, root)
    };
    drop_privileges(uid, gid)?;
    super::root::open(&root, ".", libc::O_PATH)?;
    if container.is_some() {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        // 已切换到授权卷和执行器 UID。存量目录的所有者和模式由 Root::new 核验，绝不修权。
        match std::fs::DirBuilder::new().mode(0o700).create(&staging) {
            Ok(()) => {
                // 共享卷的 SGID 会传给新目录和后续暂存项；仅对刚创建且仍私有的目录句柄去除此位。
                let dir = super::root::open(&root, &staging, libc::O_RDONLY | libc::O_DIRECTORY)?;
                let meta = dir.metadata()?;
                if meta.mode() & 0o7777 == 0o2700 {
                    if meta.uid() != uid || meta.gid() != gid {
                        return Err(denied(
                            "新建文件暂存目录的属主或继承组与执行身份不符，未改权限",
                        ));
                    }
                    dir.set_permissions(std::fs::Permissions::from_mode(0o700))?;
                }
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => (),
            Err(e) => {
                return Err(io::Error::new(
                    e.kind(),
                    format!("创建文件授权暂存目录失败：{e}"),
                ));
            }
        }
    }
    let mut root = Root::new(root, staging, uid)?;
    root.shared_gid = container.map(|_| gid);
    let root = Arc::new(root);
    let status = unsafe { libc::signal(libc::SIGTERM, stop as *const () as libc::sighandler_t) };
    if status == libc::SIG_ERR {
        return Err(io::Error::last_os_error());
    }
    serve(listener, root, generation, peer)
}

#[cfg(test)]
mod container_tests;

fn privatize_mounts() -> io::Result<()> {
    rc(unsafe { libc::unshare(libc::CLONE_NEWNS) }).map_err(|e| {
        io::Error::new(
            e.kind(),
            format!("cannot isolate executor mount namespace: {e}"),
        )
    })?;
    rc(unsafe {
        libc::mount(
            std::ptr::null(),
            c"/".as_ptr(),
            std::ptr::null(),
            libc::MS_REC | libc::MS_PRIVATE,
            std::ptr::null(),
        )
    })
    .map_err(|e| {
        io::Error::new(
            e.kind(),
            format!("cannot make executor mounts private: {e}"),
        )
    })
}

fn seal_system_views() -> io::Result<()> {
    for (path, raw) in [("/proc", c"/proc"), ("/sys", c"/sys"), ("/dev", c"/dev")] {
        let mut detached = 0;
        loop {
            match std::fs::symlink_metadata(path) {
                Err(e) if e.kind() == io::ErrorKind::NotFound => break,
                Err(e) => return Err(e),
                Ok(m) if !m.is_dir() => {
                    return Err(denied("executor system view is not a real directory"));
                }
                Ok(_) => (),
            }
            if unsafe { libc::umount2(raw.as_ptr(), libc::MNT_DETACH | libc::UMOUNT_NOFOLLOW) } == 0
            {
                detached += 1;
                if detached > 32 {
                    return Err(denied("too many stacked executor system mounts"));
                }
                continue;
            }
            let error = io::Error::last_os_error();
            if error.raw_os_error() != Some(libc::EINVAL) {
                return Err(error);
            }
            if std::fs::read_dir(path)?.next().transpose()?.is_some() {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!("executor system view {path} is not empty after detach"),
                ));
            }
            break;
        }
    }
    Ok(())
}

fn rc(result: i32) -> io::Result<()> {
    if result == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}
fn inherited_listener() -> io::Result<UnixListener> {
    if std::env::var("LISTEN_FDS").ok().as_deref() != Some("1")
        || std::env::var("LISTEN_PID")
            .ok()
            .and_then(|v| v.parse::<u32>().ok())
            != Some(std::process::id())
    {
        return Err(denied("systemd socket activation FD is required"));
    }
    let mut is_listener: libc::c_int = 0;
    let mut size = size_of::<libc::c_int>() as libc::socklen_t;
    rc(unsafe {
        libc::getsockopt(
            3,
            libc::SOL_SOCKET,
            libc::SO_ACCEPTCONN,
            (&mut is_listener as *mut libc::c_int).cast(),
            &mut size,
        )
    })?;
    if is_listener != 1 || unsafe { libc::fcntl(3, libc::F_SETFD, libc::FD_CLOEXEC) } < 0 {
        return Err(denied("invalid systemd listening socket"));
    }
    let fd = unsafe { UnixListener::from_raw_fd(3) };
    if fd.local_addr()?.as_pathname().is_none() {
        return Err(denied("systemd must use a named Unix socket"));
    }
    fd.set_nonblocking(true)?;
    Ok(fd)
}

fn container_root(node: &str, peer: u32, dev: u64, ino: u64) -> io::Result<(UnixListener, File)> {
    use std::os::unix::fs::{PermissionsExt, chown};
    let id = uuid::Uuid::parse_str(node).map_err(|_| invalid("容器文件执行器节点编号无效"))?;
    if peer == 0 || id.is_nil() || unsafe { libc::geteuid() } != 0 {
        return Err(denied(
            "容器文件执行器必须由受管入口启动，并指定非 root 调用方",
        ));
    }
    let socket = format!("/run/gsm-file-manager/{}.sock", id.simple());
    let root = open_mount(dev, ino)?;
    let listener = UnixListener::bind(&socket)?;
    listener.set_nonblocking(true)?;
    std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o600))?;
    chown(&socket, Some(peer), None)?;
    // 不重新挂载游戏卷。只进入已核验的卷根，随后永久撤销 chroot 能力；
    // 原有 openat2 继续逐段拒绝链接、子挂载和越界路径。
    rc(unsafe { libc::fchdir(root.as_raw_fd()) })?;
    rc(unsafe { libc::chroot(c".".as_ptr()) })?;
    rc(unsafe { libc::chdir(c"/".as_ptr()) })?;
    // 新建的受管实例目录供管理、游戏两个身份共用数据组；不修改已有目录。
    unsafe { libc::umask(0o007) };
    Ok((listener, root))
}

fn open_mount(dev: u64, ino: u64) -> io::Result<File> {
    use std::os::unix::fs::OpenOptionsExt;
    let root = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open("/data")?;
    let meta = root.metadata()?;
    if meta.dev() != dev || meta.ino() != ino {
        return Err(changed());
    }
    Ok(root)
}

fn configure_mount(dev: u64, ino: u64) -> io::Result<File> {
    let root = open_mount(dev, ino)?;
    // Bind remount only restricts the already pinned service mount; it never mounts a caller path.
    let mut v: libc::statvfs = unsafe { std::mem::zeroed() };
    rc(unsafe { libc::fstatvfs(root.as_raw_fd(), &mut v) })?;
    let mut flags =
        libc::MS_BIND | libc::MS_REMOUNT | libc::MS_NODEV | libc::MS_NOSUID | libc::MS_NOEXEC;
    for (st, ms) in [
        (libc::ST_RDONLY, libc::MS_RDONLY),
        (libc::ST_NOATIME, libc::MS_NOATIME),
        (libc::ST_NODIRATIME, libc::MS_NODIRATIME),
        // Linux statvfs ST_RELATIME is 4096; musl does not export the constant.
        (4096, libc::MS_RELATIME),
    ] {
        if v.f_flag & st != 0 {
            flags |= ms;
        }
    }
    rc(unsafe {
        libc::mount(
            std::ptr::null(),
            c"/data".as_ptr(),
            std::ptr::null(),
            flags,
            std::ptr::null(),
        )
    })?;
    rc(unsafe { libc::fstatvfs(root.as_raw_fd(), &mut v) })?;
    if v.f_flag & (libc::ST_NODEV | libc::ST_NOSUID | libc::ST_NOEXEC)
        != (libc::ST_NODEV | libc::ST_NOSUID | libc::ST_NOEXEC)
    {
        return Err(denied("unsafe data mount flags"));
    }
    Ok(root)
}

fn drop_privileges(uid: u32, gid: u32) -> io::Result<()> {
    #[repr(C)]
    struct Header {
        version: u32,
        pid: i32,
    }
    #[repr(C)]
    struct Caps {
        effective: u32,
        permitted: u32,
        inheritable: u32,
    }
    let header = Header {
        version: 0x20080522,
        pid: 0,
    };
    let snapshot = || {
        let mut caps = [
            Caps {
                effective: 0,
                permitted: 0,
                inheritable: 0,
            },
            Caps {
                effective: 0,
                permitted: 0,
                inheritable: 0,
            },
        ];
        let observed = unsafe { libc::syscall(libc::SYS_capget, &header, caps.as_mut_ptr()) } == 0;
        observed.then_some((
            u64::from(caps[0].effective) | (u64::from(caps[1].effective) << 32),
            u64::from(caps[0].permitted) | (u64::from(caps[1].permitted) << 32),
        ))
    };
    const MASK: u32 = (1 << 0) | (1 << 1) | (1 << 3); // CHOWN, DAC_OVERRIDE, FOWNER
    const TEMPORARY: u32 = MASK | (1 << 8); // SETPCAP
    let prctl = |op, arg: libc::c_ulong| unsafe {
        libc::prctl(
            op,
            arg,
            0 as libc::c_ulong,
            0 as libc::c_ulong,
            0 as libc::c_ulong,
        )
    };
    rc(prctl(
        libc::PR_CAP_AMBIENT,
        libc::PR_CAP_AMBIENT_CLEAR_ALL as libc::c_ulong,
    ))?;
    rc(prctl(libc::PR_SET_NO_NEW_PRIVS, 1))?;
    rc(prctl(libc::PR_SET_KEEPCAPS, 1))?;
    // 启动阶段尚未创建线程。直接修改当前线程的凭据。
    rc(unsafe {
        libc::syscall(
            libc::SYS_setgroups,
            0 as libc::c_ulong,
            std::ptr::null::<libc::gid_t>(),
        )
    } as i32)?;
    rc(unsafe {
        libc::syscall(
            libc::SYS_setresgid,
            gid as libc::c_ulong,
            gid as libc::c_ulong,
            gid as libc::c_ulong,
        )
    } as i32)?;
    let before_uid = snapshot();
    if unsafe {
        libc::syscall(
            libc::SYS_setresuid,
            uid as libc::c_ulong,
            uid as libc::c_ulong,
            uid as libc::c_ulong,
        )
    } != 0
    {
        let cause = io::Error::last_os_error();
        return Err(io::Error::new(
            cause.kind(),
            format!(
                "setresuid({uid}) failed (euid={}, egid={}, capabilities before UID transition={before_uid:x?}): {cause}",
                unsafe { libc::geteuid() },
                unsafe { libc::getegid() }
            ),
        ));
    }
    if snapshot()
        .is_none_or(|(_, permitted)| permitted & u64::from(TEMPORARY) != u64::from(TEMPORARY))
    {
        return Err(denied(
            "executor lacks permitted capabilities needed for final capability restriction",
        ));
    }
    let set_capabilities = |mask| {
        let data = [
            Caps {
                effective: mask,
                permitted: mask,
                inheritable: 0,
            },
            Caps {
                effective: 0,
                permitted: 0,
                inheritable: 0,
            },
        ];
        rc(unsafe { libc::syscall(libc::SYS_capset, &header, data.as_ptr()) } as i32)
    };
    set_capabilities(TEMPORARY)?;
    let limit = (0..64u32).try_fold(0u32, |last, cap| {
        match prctl(libc::PR_CAPBSET_READ, cap as libc::c_ulong) {
            0 => Ok(cap + 1),
            1 if u64::from(MASK) & (1u64 << cap) != 0 => Ok(cap + 1),
            1 => {
                rc(prctl(libc::PR_CAPBSET_DROP, cap as libc::c_ulong))?;
                Ok(cap + 1)
            }
            _ if io::Error::last_os_error().raw_os_error() == Some(libc::EINVAL) => Ok(last),
            _ => Err(io::Error::last_os_error()),
        }
    })?;
    set_capabilities(MASK)?;
    rc(prctl(libc::PR_SET_KEEPCAPS, 0))?;
    rc(prctl(libc::PR_SET_DUMPABLE, 0))?;
    let correct_bounding = limit > 3
        && (0..limit).all(|cap| {
            prctl(libc::PR_CAPBSET_READ, cap as libc::c_ulong)
                == i32::from(u64::from(MASK) & (1u64 << cap) != 0)
        });
    if !correct_bounding
        || snapshot() != Some((u64::from(MASK), u64::from(MASK)))
        || prctl(libc::PR_GET_NO_NEW_PRIVS, 0) != 1
    {
        return Err(denied("executor final capability verification failed"));
    }
    if unsafe { libc::geteuid() } != uid
        || unsafe { libc::getegid() } != gid
        || unsafe { libc::getgroups(0, std::ptr::null_mut()) } != 0
    {
        return Err(denied("executor identity verification failed"));
    }
    Ok(())
}

fn serve(listener: UnixListener, root: Arc<Root>, generation: String, peer: u32) -> io::Result<()> {
    const MAX_CONNECTIONS: usize = 64;
    let mut workers: Vec<(Arc<Mutex<Option<UnixStream>>>, thread::JoinHandle<()>)> = vec![];
    let generation: Arc<str> = generation.into();
    let lock = Arc::new(Mutex::new(()));
    while !STOPPING.load(Ordering::Relaxed) {
        let mut i = 0;
        while i < workers.len() {
            if workers[i].1.is_finished() {
                let (_, handle) = workers.swap_remove(i);
                let _ = handle.join();
            } else {
                i += 1;
            }
        }
        match listener.accept() {
            Ok((stream, _)) => {
                if workers.len() >= MAX_CONNECTIONS
                    || !matches!(peer_uid(&stream), Ok(actual) if actual == peer)
                {
                    continue;
                }
                stream.set_write_timeout(Some(TIMEOUT))?;
                let tracked = Arc::new(Mutex::new(Some(stream.try_clone()?)));
                let track = tracked.clone();
                let root = root.clone();
                let generation = generation.clone();
                let lock = lock.clone();
                let worker = thread::Builder::new().spawn(move || {
                    let _ = session(stream, &root, &generation, &lock, peer);
                    if let Ok(mut tracked) = track.lock() {
                        tracked.take();
                    }
                })?;
                workers.push((tracked, worker));
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                // 有连接立即接收；仍至多每 10 ms 复核退出信号并回收会话。
                let mut fd = libc::pollfd {
                    fd: listener.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                };
                if unsafe { libc::poll(&mut fd, 1, 10) } < 0 {
                    let error = io::Error::last_os_error();
                    if error.kind() != io::ErrorKind::Interrupted {
                        return Err(error);
                    }
                }
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => (),
            Err(e) => return Err(e),
        }
    }
    drop(listener);
    for (stream, _) in &workers {
        if let Ok(guard) = stream.lock() {
            if let Some(stream) = guard.as_ref() {
                let _ = stream.shutdown(std::net::Shutdown::Read);
            }
        }
    }
    for (_, worker) in workers {
        let _ = worker.join();
    }
    Ok(())
}

#[derive(Default)]
struct Session {
    reader: Option<File>,
    writer: Option<StagedFile>,
    directory: Option<StagedDirectory>,
    clone: Option<CloneContext>,
    instance: Option<Arc<Root>>,
}

/// 克隆事务的源目录上下文；源目录句柄在 CloneBegin 时固定，会话内全部
/// 克隆读取相对该句柄解析，发布前据此复核属主、根权限与路径未被掉包。
pub(super) struct CloneContext {
    pub(super) source_path: String,
    pub(super) proof: crate::DirectoryProof,
    pub(super) source: File,
    /// 待发布符号链接表；发布前整体复核链式展开不越界。
    pub(super) staged_links: std::collections::BTreeMap<String, String>,
}

/// 把克隆读取路径换算为相对固定源目录句柄的路径；越出源目录一律拒绝。
fn clone_rel(context: &CloneContext, path: &str) -> io::Result<String> {
    let path = path.strip_prefix('/').unwrap_or(path);
    if path == context.source_path {
        return Ok(".".to_string());
    }
    let prefix = format!("{}/", context.source_path);
    let rel = match path.strip_prefix(&prefix) {
        Some(rest) if !rest.is_empty() => rest,
        _ => return Err(denied("克隆读取路径不在已固定的源目录内")),
    };
    let rel = relative_components(rel)?;
    Ok(rel.join("/"))
}

/// B5：请求的执行路径；慢速准备阶段已在锁外完成的请求走极短发布临界区。
enum Dispatch {
    Slow(Prepared),
    Deferred(Request),
}

/// B5：锁外准备完成的慢速发布/清理状态。
enum Prepared {
    /// 克隆整树发布：属主继承、根权限恢复与整树刷盘已完成。
    CloneCommit(PreparedCloneCommit),
    /// 暂存单文件提交：目标复核、属主/权限恢复与刷盘已完成。
    FileCommit(PreparedFile),
    /// 大树取消清理：私有暂存树内容遍历已完成。
    TreeAbort(StagedDirectory),
}

pub(super) fn session(
    mut stream: UnixStream,
    root: &Root,
    generation: &str,
    lock: &Mutex<()>,
    peer_uid: u32,
) -> io::Result<()> {
    let mut state = Session::default();
    let mut first = true;
    let mut binary = false;
    while !STOPPING.load(Ordering::Relaxed) {
        let frame = receive(&mut stream)?;
        let mut negotiate = false;
        let reply = match frame {
            Call::Probe(Request::Generation {}) => Ok(Value::Text(generation.into())),
            Call::Scoped(Scoped {
                generation: supplied,
                request,
                body_version,
            }) if supplied == generation => {
                if let Some(version) = body_version {
                    let inner = match &request {
                        Request::Instance { request, .. } => request.as_ref(),
                        other => other,
                    };
                    if !first
                        || version != BODY_VERSION
                        || !matches!(
                            inner,
                            Request::OpenRead { .. }
                                | Request::BeginWrite { .. }
                                | Request::BeginDirectory { .. }
                                | Request::BeginImport { .. }
                                | Request::CloneBegin { .. }
                                | Request::OpenReadClone { .. }
                        )
                    {
                        return Err(invalid(
                            "文件正文只能在首次开流时协商支持的版本，已关闭连接",
                        ));
                    }
                    negotiate = true;
                }
                let request = match request {
                    Request::WriteBinary { size } if binary && state.writer.is_some() => {
                        // 等待正文时不持有操作锁，收齐后仍经 apply 复核作用域和写入状态。
                        receive_write(&mut stream, size)?
                    }
                    Request::WriteBinary { .. } => {
                        return Err(invalid("没有已协商的写入会话，已关闭连接"));
                    }
                    Request::Write { .. } if binary => {
                        return Err(invalid("文件正文格式发生变化，已关闭连接"));
                    }
                    request => request,
                };
                if matches!(request, Request::Read { .. } | Request::Write { .. })
                    || matches!(
                        request,
                        Request::CloneList { .. }
                            | Request::CloneStat { .. }
                            | Request::OpenReadClone { .. }
                    )
                {
                    if STOPPING.load(Ordering::Relaxed) {
                        return Err(denied("文件授权正在撤销，已停止传输"));
                    }
                    // 克隆的源端扫描与块读相对会话内固定的源目录句柄解析，
                    // 属会话私有读操作；不进全局操作锁，避免大目录遍历阻塞其他会话。
                    state.apply(root, request, peer_uid)
                } else {
                    // B5：克隆整树发布、暂存文件刷盘提交与大树取消清理的慢速
                    // 阶段先在锁外完成；仅最终原路径复核 + 目标父校验 + move_at
                    // 原子发布（或共享暂存根目录项删除）在极短临界区内串行持锁，
                    // 不拖垮并行普通请求与发布后绑定回读。宿主进程仍可能移动
                    // 已经打开的 inode。
                    match state.dispatch_prepare(request) {
                        Ok(Dispatch::Slow(prepared)) => {
                            let _guard = lock
                                .lock()
                                .map_err(|_| io::Error::other("operation lock poisoned"))?;
                            if STOPPING.load(Ordering::Relaxed) {
                                return Err(denied("authorization is stopping"));
                            }
                            state.finish_slow(root, prepared)
                        }
                        Ok(Dispatch::Deferred(request)) => {
                            let _guard = lock
                                .lock()
                                .map_err(|_| io::Error::other("operation lock poisoned"))?;
                            if STOPPING.load(Ordering::Relaxed) {
                                Err(denied("authorization is stopping"))
                            } else {
                                state.apply(root, request, peer_uid)
                            }
                        }
                        Err(error) => Err(error),
                    }
                }
            }
            _ => {
                let reply: Reply = Err(denied("invalid or stale authorization generation").into());
                return send(&mut stream, &reply);
            }
        };
        first = false;
        let reply: Reply = reply.map_err(Failure::from);
        if negotiate {
            binary = reply.is_ok();
            send(
                &mut stream,
                &reply.map(|value| Opened::Negotiated(BODY_VERSION, value)),
            )?;
        } else {
            send_reply(&mut stream, binary, reply)?;
        }
    }
    Ok(())
}
impl Session {
    /// B5：识别慢速克隆相关请求并在锁外完成其慢速准备阶段；
    /// 其余请求原样交回持锁路径。
    fn dispatch_prepare(&mut self, request: Request) -> io::Result<Dispatch> {
        match request {
            Request::CommitCloneInheriting {} if self.directory.is_some() => {
                let context = self
                    .clone
                    .take()
                    .ok_or_else(|| invalid("没有进行中的目录克隆事务"))?;
                let directory = self.directory.take().expect("directory checked");
                let prepared = directory.prepare_clone_commit(&context)?;
                Ok(Dispatch::Slow(Prepared::CloneCommit(prepared)))
            }
            Request::Commit if self.writer.is_some() => {
                let writer = self.writer.take().expect("writer checked");
                let prepared = writer.prepare_publish(None)?;
                Ok(Dispatch::Slow(Prepared::FileCommit(prepared)))
            }
            Request::CommitBefore { unix_ms }
                if self.writer.is_some() && self.instance.is_some() && self.directory.is_none() =>
            {
                let writer = self.writer.take().expect("writer checked");
                let prepared = writer.prepare_commit_before(unix_ms)?;
                Ok(Dispatch::Slow(Prepared::FileCommit(prepared)))
            }
            Request::Abort if self.directory.is_some() && self.writer.is_none() => {
                self.clone = None;
                let directory = self.directory.take().expect("directory checked");
                // B5：整树清理遍历在锁外完成；锁内只剩共享暂存根目录项删除。
                directory.clean_tree_only()?;
                Ok(Dispatch::Slow(Prepared::TreeAbort(directory)))
            }
            other => Ok(Dispatch::Deferred(other)),
        }
    }

    /// B5：持锁后的极短发布/清理临界区。
    fn finish_slow(&self, root: &Root, prepared: Prepared) -> io::Result<Value> {
        match prepared {
            Prepared::CloneCommit(prepared) => prepared.finish(root).map(|()| Value::Unit(())),
            Prepared::FileCommit(prepared) => prepared.finish_publish().map(Value::Entry),
            Prepared::TreeAbort(directory) => {
                directory.abort_after_clean().map(|()| Value::Unit(()))
            }
        }
    }

    fn apply(&mut self, root: &Root, request: Request, peer_uid: u32) -> io::Result<Value> {
        let request = match request {
            Request::Instance {
                root: path,
                proof,
                request,
            } => {
                if self.instance.is_some()
                    || self.writer.is_some()
                    || self.reader.is_some()
                    || self.directory.is_some()
                    || !matches!(
                        *request,
                        Request::Stat { .. }
                            | Request::List { .. }
                            | Request::MetadataPage { .. }
                            | Request::OpenRead { .. }
                            | Request::BeginWrite { .. }
                            | Request::BeginDirectory { .. }
                            | Request::Mkdir { .. }
                            | Request::MoveDirectory { .. }
                            | Request::InstanceProof { .. }
                            | Request::Rename { .. }
                            | Request::InstanceMove { .. }
                            | Request::Delete { .. }
                    )
                {
                    return Err(invalid("实例作用域或执行器操作无效"));
                }
                self.instance = Some(Arc::new(root.instance(&path, proof, peer_uid)?));
                *request
            }
            other => other,
        };
        let scope = self.instance.clone();
        if let Some(root) = scope.as_deref()
            && !matches!(request, Request::Abort)
        {
            if matches!(
                request,
                Request::DirectoryProof { .. }
                    | Request::CreateBoundDirectory { .. }
                    | Request::RemoveBoundDirectory { .. }
            ) {
                return Err(invalid("实例作用域不支持宿主目录维护"));
            }
            root.check()?;
        }
        self.apply_at(scope.as_deref().unwrap_or(root), request, peer_uid)
    }

    fn apply_at(&mut self, root: &Root, request: Request, peer_uid: u32) -> io::Result<Value> {
        // 克隆的源端读取相对会话内固定的源目录句柄解析，且必须存在克隆事务。
        match request {
            Request::CloneList {
                path,
                after,
                limit,
                exclude_top_level,
            } => {
                let context = self
                    .clone
                    .as_ref()
                    .ok_or_else(|| invalid("没有进行中的目录克隆事务"))?;
                let rel = clone_rel(context, &path)?;
                return root
                    .clone_list(
                        &context.source,
                        &rel,
                        after.as_deref(),
                        limit,
                        &exclude_top_level,
                    )
                    .map(Value::CloneNodes);
            }
            Request::OpenReadClone { path } => {
                let context = self
                    .clone
                    .as_ref()
                    .ok_or_else(|| invalid("没有进行中的目录克隆事务"))?;
                let rel = clone_rel(context, &path)?;
                let (reader, entry) = root.read_clone(&context.source, &rel)?;
                self.reader = Some(reader);
                return Ok(Value::Entry(entry));
            }
            Request::CloneStat { path } => {
                let context = self
                    .clone
                    .as_ref()
                    .ok_or_else(|| invalid("没有进行中的目录克隆事务"))?;
                let rel = clone_rel(context, &path)?;
                return root.stat_clone(&context.source, &rel).map(Value::Entry);
            }
            _ => (),
        }
        // 在途暂存文件的块读；无论暂存写入器是否同时活跃都由读取器应答。
        if let Request::Read { offset, size } = &request
            && let Some(reader) = &self.reader
        {
            if *size > CHUNK_SIZE {
                return Err(invalid("invalid reader command"));
            }
            if self.instance.is_some() && reader.metadata()?.nlink() != 1 {
                return Err(denied("在途文件已出现硬链接"));
            }
            let mut bytes = vec![0; *size];
            let n = reader.read_at(&mut bytes, *offset)?;
            bytes.truncate(n);
            return Ok(Value::Bytes(bytes));
        }
        if let Some(writer) = &mut self.writer {
            return match request {
                Request::Write { data } if data.len() <= CHUNK_SIZE => {
                    writer.write(&data).map(|()| Value::Unit(()))
                }
                Request::Commit => self.writer.take().unwrap().commit().map(Value::Entry),
                Request::CommitBefore { unix_ms }
                    if self.instance.is_some() && self.directory.is_none() =>
                {
                    self.writer
                        .take()
                        .unwrap()
                        .commit_before(unix_ms)
                        .map(Value::Entry)
                }
                Request::Abort => self
                    .writer
                    .take()
                    .unwrap()
                    .abort()
                    .map(|()| Value::Unit(())),
                _ => Err(invalid("writer command or size invalid")),
            };
        }
        if let Some(dir) = &self.directory {
            return match request {
                // B1：克隆会话内只允许经 CommitCloneInheriting 发布；普通
                // 提交会绕过整表链接校验、根权限恢复与源证明复核，必须拒绝。
                Request::CommitInheriting { reference }
                    if self.instance.is_some() && self.clone.is_none() =>
                {
                    self.directory
                        .take()
                        .unwrap()
                        .commit_inheriting(root, &reference)
                        .map(|()| Value::Unit(()))
                }
                Request::StageMkdir { path } => dir.mkdir(&path).map(|()| Value::Unit(())),
                Request::StageMkdirMode { path, mode } => {
                    dir.mkdir_mode(&path, mode).map(|()| Value::Unit(()))
                }
                Request::StageBeginWrite { path } => {
                    self.writer = Some(dir.writer(&path)?);
                    Ok(Value::Unit(()))
                }
                Request::StageBeginWriteMode { path, mode } => {
                    self.writer = Some(dir.writer_mode(&path, mode)?);
                    Ok(Value::Unit(()))
                }
                Request::StageSymlink { path, link } => {
                    // StageSymlink 严格限定在活跃克隆会话内；普通 BeginDirectory
                    // 会话拒绝。写入前执行器再做一次平台词法边界校验。
                    let context = match self.clone.as_mut() {
                        Some(context) => context,
                        None => {
                            return Err(invalid("StageSymlink 仅可在活跃的目录克隆会话中调用"));
                        }
                    };
                    let parent = path.rsplit_once('/').map_or("", |(parent, _)| parent);
                    crate::clone::normalize_link(parent, &link, false).map_err(|error| {
                        io::Error::new(
                            error.kind(),
                            format!("暂存符号链接 {path}（目标 {link:?}）越界：{error}"),
                        )
                    })?;
                    let dir = self
                        .directory
                        .as_ref()
                        .ok_or_else(|| invalid("没有已开始的暂存目录事务"))?;
                    dir.symlink(&path, &link)?;
                    context.staged_links.insert(path, link);
                    Ok(Value::Unit(()))
                }
                Request::StageChmod { path, mode } => {
                    dir.chmod(&path, mode).map(|()| Value::Unit(()))
                }
                Request::StagePublishChild { path } => {
                    dir.publish_child(&path).map(|()| Value::Unit(()))
                }
                Request::StageProof {} => dir.proof().map(Value::Proof),
                // CommitCloneInheriting 经 B5 两阶段路径发布：慢速准备阶段在
                // 锁外完成，这里不再有同步回退路径，防止绕过短锁发布区间。
                Request::Commit if self.clone.is_none() => self
                    .directory
                    .take()
                    .unwrap()
                    .commit()
                    .map(|()| Value::Unit(())),
                Request::Abort => {
                    self.clone = None;
                    self.directory
                        .take()
                        .unwrap()
                        .abort()
                        .map(|()| Value::Unit(()))
                }
                _ => Err(invalid("invalid directory transaction command")),
            };
        }
        if let Some(reader) = &self.reader {
            if matches!(request, Request::ReadExecuteBits {}) && self.instance.is_some() {
                let meta = reader.metadata()?;
                if !meta.is_file() || meta.nlink() != 1 {
                    return Err(denied("实例文件已变化，不能读取执行位"));
                }
                return Ok(Value::ExecuteBits(meta.mode() & 0o111));
            }
            if matches!(request, Request::Abort) {
                // 发布阶段已自动清理的克隆事务带着在途读取器收尾 Abort：
                // 报告成功，让插件保留发布前的确定失败（B10）。
                return Ok(Value::Unit(()));
            }
            return Err(invalid("invalid reader command"));
        }
        match request {
            Request::InstanceProof { path } if self.instance.is_some() => {
                root.directory_proof(&path).map(Value::Proof)
            }
            Request::MoveDirectory { from, to, expected } if self.instance.is_some() => root
                .move_directory(&from, &to, &expected)
                .map(|()| Value::Unit(())),
            Request::IdentityPublishVersion {}
            | Request::DirectoryBindingVersion {}
            | Request::InstanceVersion {}
            | Request::InstanceBatchVersion {}
            | Request::MetadataVersion {}
            | Request::ImportVersion {}
            | Request::CloneVersion {} => Ok(Value::Text("1".into())),
            Request::CloneBegin {
                source,
                target,
                expected,
            } => {
                let session = root.clone_stage(&source, &target, expected.as_ref())?;
                self.directory = Some(session.staged);
                self.clone = Some(CloneContext {
                    source_path: session.source_path,
                    proof: session.proof.clone(),
                    source: session.source,
                    staged_links: std::collections::BTreeMap::new(),
                });
                Ok(Value::CloneBegin(crate::clone::CloneBeginInfo {
                    source: session.proof,
                    uid: session.owner.0,
                    gid: session.owner.1,
                }))
            }
            Request::DirectoryProof { path } => root.directory_proof(&path).map(Value::Proof),
            Request::CreateBoundDirectory { path, parent } => root
                .create_bound_directory(&path, &parent, peer_uid)
                .map(Value::Proof),
            Request::RemoveBoundDirectory { path, proof } => root
                .remove_bound_directory(&path, &proof)
                .map(Value::Removed),
            Request::Stat { path } => root.stat(&path).map(Value::Entry),
            Request::MetadataPage { path, offset } if self.instance.is_some() => {
                root.metadata_page(&path, offset).map(Value::MetadataPage)
            }
            Request::List { path, after, limit } => root
                .list(&path, after.as_deref(), limit)
                .map(Value::Entries),
            Request::OpenRead { path } => {
                let (reader, e) = root.read(&path)?;
                self.reader = Some(reader);
                Ok(Value::Entry(e))
            }
            Request::BeginWrite { path, mode } => {
                self.writer = Some(root.writer(&path, mode)?);
                Ok(Value::Unit(()))
            }
            Request::BeginDirectory { path } => {
                self.directory = Some(root.directory(&path)?);
                Ok(Value::Unit(()))
            }
            Request::BeginImport { path, parent } if self.instance.is_none() => {
                self.directory = Some(root.import_directory(&path, parent, peer_uid)?);
                Ok(Value::Unit(()))
            }
            Request::Mkdir { path } => root.mkdir(&path).map(|()| Value::Unit(())),
            Request::Rename { from, to } => root.rename(&from, &to).map(|()| Value::Unit(())),
            Request::InstanceMove {
                from,
                to,
                source,
                target,
            } if self.instance.is_some() => root
                .instance_move(&from, &to, &source, target.as_deref())
                .map(|()| Value::Unit(())),
            Request::Delete {
                path,
                directory,
                expected,
            } => root
                .delete(&path, directory, expected.as_deref())
                .map(|()| Value::Unit(())),
            // 发布阶段已由执行器自动清理的暂存事务再次收到 Abort 属正常收尾：
            // 报告成功而非错误，让插件保留发布前的确定失败（B10）。
            Request::Abort => Ok(Value::Unit(())),
            _ => Err(invalid("invalid operation for fresh IPC connection")),
        }
    }
}
