use super::{
    root::{Root, StagedDirectory, StagedFile},
    wire::*,
};
use crate::{CHUNK_SIZE, changed, denied, invalid};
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
    instance: Option<Arc<Root>>,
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
                if matches!(request, Request::Read { .. } | Request::Write { .. }) {
                    if STOPPING.load(Ordering::Relaxed) {
                        return Err(denied("文件授权正在撤销，已停止传输"));
                    }
                    state.apply(root, request, peer_uid)
                } else {
                    // 串行裁决执行器内操作；宿主进程仍可能移动已经打开的 inode。
                    let _guard = lock
                        .lock()
                        .map_err(|_| io::Error::other("operation lock poisoned"))?;
                    if STOPPING.load(Ordering::Relaxed) {
                        Err(denied("authorization is stopping"))
                    } else {
                        state.apply(root, request, peer_uid)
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
                Request::CommitInheriting { reference } if self.instance.is_some() => self
                    .directory
                    .take()
                    .unwrap()
                    .commit_inheriting(root, &reference)
                    .map(|()| Value::Unit(())),
                Request::StageMkdir { path } => dir.mkdir(&path).map(|()| Value::Unit(())),
                Request::StageBeginWrite { path } => {
                    self.writer = Some(dir.writer(&path)?);
                    Ok(Value::Unit(()))
                }
                Request::StagePublishChild { path } => {
                    dir.publish_child(&path).map(|()| Value::Unit(()))
                }
                Request::StageProof {} => dir.proof().map(Value::Proof),
                Request::Commit => self
                    .directory
                    .take()
                    .unwrap()
                    .commit()
                    .map(|()| Value::Unit(())),
                Request::Abort => self
                    .directory
                    .take()
                    .unwrap()
                    .abort()
                    .map(|()| Value::Unit(())),
                _ => Err(invalid("invalid directory transaction command")),
            };
        }
        if let Some(reader) = &self.reader {
            return match request {
                Request::Read { offset, size } if size <= CHUNK_SIZE => {
                    if self.instance.is_some() && reader.metadata()?.nlink() != 1 {
                        return Err(denied("在途文件已出现硬链接"));
                    }
                    let mut bytes = vec![0; size];
                    let n = reader.read_at(&mut bytes, offset)?;
                    bytes.truncate(n);
                    Ok(Value::Bytes(bytes))
                }
                _ => Err(invalid("invalid reader command")),
            };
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
            | Request::InstanceBatchVersion {} => Ok(Value::Text("1".into())),
            Request::DirectoryProof { path } => root.directory_proof(&path).map(Value::Proof),
            Request::CreateBoundDirectory { path, parent } => root
                .create_bound_directory(&path, &parent, peer_uid)
                .map(Value::Proof),
            Request::RemoveBoundDirectory { path, proof } => root
                .remove_bound_directory(&path, &proof)
                .map(Value::Removed),
            Request::Stat { path } => root.stat(&path).map(Value::Entry),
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
            _ => Err(invalid("invalid operation for fresh IPC connection")),
        }
    }
}
