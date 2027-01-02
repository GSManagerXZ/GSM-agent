use super::wire::*;
#[path = "clone.rs"]
mod clone;
#[cfg(test)]
mod tests;
use crate::{
    DirectoryBinding, DirectoryProof, Entry, WriteMode, changed, denied, invalid, unsupported,
};
pub(crate) use clone::CloneStage;
use serde::{Deserialize, de::DeserializeOwned};
use std::{
    ffi::OsStr,
    fs::OpenOptions,
    io::{self, Read, Seek, SeekFrom, Write},
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd},
        unix::{
            ffi::OsStrExt,
            fs::{MetadataExt, OpenOptionsExt},
            net::UnixStream,
        },
    },
    sync::{Arc, Mutex},
};

#[derive(Clone)]
pub(in crate::linux) struct Connection {
    stream: Arc<Mutex<Option<UnixStream>>>,
    generation: String,
    root: Option<String>,
    binary: bool,
}
impl Connection {
    fn verified_generation(&self) -> io::Result<String> {
        let result: String = self.exchange(&Call::Probe(Request::Generation {}), false)?;
        if result != self.generation {
            return Err(changed());
        }
        Ok(result)
    }
    fn binding_version(&self) -> io::Result<bool> {
        self.version(Request::DirectoryBindingVersion {})
    }
    fn version(&self, request: Request) -> io::Result<bool> {
        match self.call::<String>(request, false) {
            Ok(version) => Ok(version == "1"),
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::UnexpectedEof
                        | io::ErrorKind::ConnectionReset
                        | io::ErrorKind::InvalidData
                ) =>
            {
                Ok(false)
            }
            Err(error) => Err(error),
        }
    }
    fn call<T: DeserializeOwned>(&self, req: Request, mutation: bool) -> io::Result<T> {
        self.exchange(&Call::scoped(&self.generation, req), mutation)
    }
    fn open<T: DeserializeOwned>(&mut self, req: Request) -> io::Result<T> {
        let call = Call::Scoped(Scoped {
            generation: self.generation.clone(),
            request: req,
            body_version: Some(BODY_VERSION),
        });
        let (value, binary) = self.transaction(false, |stream| {
            Ok(match request::<Opened<T>>(stream, &call)? {
                Ok(Opened::Negotiated(BODY_VERSION, value)) => Ok((value, true)),
                Ok(Opened::Legacy(value)) => Ok((value, false)),
                Ok(Opened::Negotiated(_, _)) => {
                    return Err(invalid(
                        "文件执行器正文版本不兼容，已停止传输，请更新文件组件",
                    ));
                }
                Err(error) => Err(error),
            })
        })?;
        self.binary = binary;
        Ok(value)
    }
    fn exchange<T: DeserializeOwned>(&self, call: &Call, mutation: bool) -> io::Result<T> {
        self.transaction(mutation, |stream| request(stream, call))
    }
    /// B5：克隆等长耗时操作在开流前同时放宽读写超时；会话结束或连接关闭时静默返回。
    pub(crate) fn set_timeouts(&self, timeout: std::time::Duration) -> io::Result<()> {
        let state = self
            .stream
            .lock()
            .map_err(|_| io::Error::other("IPC lock poisoned"))?;
        match state.as_ref() {
            Some(stream) => {
                stream.set_read_timeout(Some(timeout))?;
                stream.set_write_timeout(Some(timeout))
            }
            None => Ok(()),
        }
    }
    // 同一把锁覆盖控制帧、正文和回执；任一帧不完整即作废所有共享句柄。
    fn transaction<T>(
        &self,
        mutation: bool,
        run: impl FnOnce(&mut UnixStream) -> io::Result<Result<T, Failure>>,
    ) -> io::Result<T> {
        let mut state = self
            .stream
            .lock()
            .map_err(|_| io::Error::other("IPC lock poisoned"))?;
        let stream = state.as_mut().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotConnected,
                "file executor connection no longer usable",
            )
        })?;
        match run(stream) {
            Ok(reply) => reply.map_err(io::Error::from),
            Err(error) => {
                *state = None;
                Err(if mutation {
                    io::Error::new(io::ErrorKind::ConnectionAborted, error)
                } else {
                    error
                })
            }
        }
    }
}

#[derive(Clone)]
pub(crate) struct Client {
    #[cfg(feature = "test-executor")]
    fixture: Option<Arc<Fixture>>,
    id: String,
    instance: Option<std::sync::Arc<DirectoryBinding>>,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Registration {
    socket: String,
    executor_uid: u32,
    generation: String,
    #[serde(default)]
    root: Option<String>,
}
impl Client {
    pub(crate) fn from_env() -> io::Result<Self> {
        Self::for_node(
            &std::env::var("GSM_FILE_NODE_ID")
                .map_err(|_| invalid("GSM_FILE_NODE_ID is not set"))?,
        )
    }
    pub(crate) fn for_node(node_id: &str) -> io::Result<Self> {
        let id = uuid::Uuid::parse_str(node_id)
            .map_err(|_| invalid("invalid node UUID"))?
            .simple()
            .to_string();
        Ok(Self {
            id,
            instance: None,
            #[cfg(feature = "test-executor")]
            fixture: None,
        })
    }
    pub(crate) fn recursive(&self) -> Self {
        self.clone()
    }
    fn registration(&self, expected: Option<&str>) -> io::Result<Registration> {
        #[cfg(feature = "test-executor")]
        if let Some(f) = &self.fixture {
            if expected.is_some_and(|generation| generation != "test") {
                return Err(changed());
            }
            return Ok(Registration {
                socket: String::new(),
                executor_uid: unsafe { libc::geteuid() },
                generation: "test".into(),
                root: Some(f.path.clone()),
            });
        }
        let mut file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(format!("/etc/gsm/file-manager/{}.json", self.id))?;
        let meta = file.metadata()?;
        if !meta.is_file() || meta.uid() != 0 || meta.mode() & 0o022 != 0 {
            return Err(denied("untrusted file executor registration"));
        }
        let mut data = Vec::new();
        (&mut file).take(8193).read_to_end(&mut data)?;
        if data.len() > 8192 {
            return Err(invalid("registration too large"));
        }
        let reg: Registration = serde_json::from_slice(&data).map_err(io::Error::other)?;
        if reg.executor_uid != 0
            || reg.socket != format!("/run/gsm-file-manager/{}.sock", self.id)
            || uuid::Uuid::parse_str(&reg.generation).is_err()
        {
            return Err(denied("invalid file executor registration"));
        }
        if expected.is_some_and(|expected| expected != reg.generation) {
            return Err(changed());
        }
        Ok(reg)
    }
    fn connect(&self, expected: Option<&str>) -> io::Result<Connection> {
        let reg = self.registration(expected)?;
        #[cfg(feature = "test-executor")]
        let stream = if let Some(task) = self.fixture.clone() {
            let (client, server) = UnixStream::pair()?;
            std::thread::spawn(move || {
                let _ = super::server::session(server, &task.root, "test", &task.lock, unsafe {
                    libc::geteuid()
                });
            });
            client
        } else {
            connect_local(&reg.socket)?
        };
        #[cfg(not(feature = "test-executor"))]
        let stream = connect_local(&reg.socket)?;
        options(&stream)?;
        if peer_uid(&stream)? != reg.executor_uid {
            return Err(denied("unexpected file executor UID"));
        }
        Ok(Connection {
            stream: Arc::new(Mutex::new(Some(stream))),
            generation: reg.generation,
            root: reg.root,
            binary: false,
        })
    }
    pub(crate) fn generation(&self) -> io::Result<String> {
        self.connect(None)?.verified_generation()
    }
    pub(crate) fn instance_capabilities(&self) -> io::Result<(String, bool, bool)> {
        let conn = self.connect(None)?;
        let generation = conn.verified_generation()?;
        let available = conn.version(Request::InstanceVersion {})?;
        let batch = available && conn.version(Request::InstanceBatchVersion {})?;
        self.registration(Some(&generation))?;
        Ok((generation, available, batch))
    }
    pub(crate) fn identity_publish_available(&self, generation: &str) -> io::Result<bool> {
        self.connect(Some(generation))?
            .version(Request::IdentityPublishVersion {})
    }
    pub(crate) fn instance_proof(
        &self,
        path: &str,
        generation: &str,
    ) -> io::Result<DirectoryProof> {
        self.perform(
            generation,
            Request::InstanceProof { path: path.into() },
            false,
        )
    }
    pub(crate) fn move_directory(
        &self,
        from: &str,
        to: &str,
        generation: &str,
        expected: &DirectoryProof,
    ) -> io::Result<()> {
        self.perform(
            generation,
            Request::MoveDirectory {
                from: from.into(),
                to: to.into(),
                expected: expected.clone(),
            },
            true,
        )
    }
    pub(crate) fn instance_available(&self, generation: &str) -> io::Result<bool> {
        self.connect(Some(generation))?
            .version(Request::InstanceVersion {})
    }
    pub(crate) fn instance_batch_available(&self, generation: &str) -> io::Result<bool> {
        self.connect(Some(generation))?
            .version(Request::InstanceBatchVersion {})
    }
    pub(crate) fn metadata_available(&self, generation: &str) -> io::Result<bool> {
        self.connect(Some(generation))?
            .version(Request::MetadataVersion {})
    }
    pub(crate) fn metadata_page(
        &self,
        path: &str,
        generation: &str,
        cursor: &mut crate::MetadataCursor,
    ) -> io::Result<crate::MetadataPage> {
        self.perform(
            generation,
            Request::MetadataPage {
                path: path.into(),
                offset: cursor.offset,
            },
            false,
        )
    }
    pub(crate) fn instance(&self, scope: &DirectoryBinding) -> io::Result<Self> {
        if scope.file_path == "/" {
            return Err(denied("文件授权根不能作为实例文件根"));
        }
        let current = self.bind_directory(&scope.file_path, &scope.generation, false, false)?;
        if &current != scope {
            return Err(changed());
        }
        Ok(Self {
            instance: Some(Arc::new(scope.clone())),
            ..self.clone()
        })
    }
    pub(crate) fn is_instance(&self) -> bool {
        self.instance.is_some()
    }
    fn scoped(&self, req: Request, generation: &str) -> io::Result<Request> {
        match &self.instance {
            Some(scope) if scope.generation == generation => Ok(Request::Instance {
                root: scope.file_path.clone(),
                proof: scope.proof.clone(),
                request: Box::new(req),
            }),
            Some(_) => Err(changed()),
            None => Ok(req),
        }
    }
    fn perform<T: DeserializeOwned>(
        &self,
        generation: &str,
        req: Request,
        mutation: bool,
    ) -> io::Result<T> {
        self.connect(Some(generation))?
            .call(self.scoped(req, generation)?, mutation)
    }
    pub(crate) fn bound_cleanup_available(&self, generation: &str) -> io::Result<bool> {
        self.connect(Some(generation))?.binding_version()
    }
    pub(crate) fn bind_directory(
        &self,
        path: &str,
        generation: &str,
        create: bool,
        host_view: bool,
    ) -> io::Result<DirectoryBinding> {
        use super::binding;
        let conn = self.connect(Some(generation))?;
        if !conn.binding_version()? {
            return Err(unsupported("现有文件执行器不支持目录绑定，请更新运行环境"));
        }
        let root = std::path::Path::new(
            conn.root
                .as_deref()
                .ok_or_else(|| denied("授权登记没有宿主根"))?,
        );
        let file_path = if host_view {
            let extra = std::path::Path::new(path)
                .strip_prefix(root)
                .map_err(|_| denied("宿主目录不在当前文件授权根内"))?;
            format!(
                "/{}",
                extra
                    .to_str()
                    .ok_or_else(|| invalid("文件视图路径不是有效 UTF-8"))?
            )
        } else {
            path.to_string()
        };
        let view = binding::view_path(&file_path)?;
        let expected: DirectoryProof =
            conn.call(Request::DirectoryProof { path: "/".into() }, false)?;
        let host_root = binding::verify_root(root, &expected)?;
        let proof: DirectoryProof = if create {
            if view.is_empty() {
                return Err(invalid("不能创建授权根"));
            }
            let parent = view.rsplit_once('/').map_or("", |(parent, _)| parent);
            let parent_proof: DirectoryProof = conn.call(
                Request::DirectoryProof {
                    path: format!("/{parent}"),
                },
                false,
            )?;
            binding::verify_target(root, &host_root, parent, &parent_proof)?;
            conn.call(
                Request::CreateBoundDirectory {
                    path: file_path.clone(),
                    parent: parent_proof,
                },
                true,
            )?
        } else {
            conn.call(
                Request::DirectoryProof {
                    path: file_path.clone(),
                },
                false,
            )?
        };
        let host_path = (|| {
            let current_root = binding::verify_root(root, &expected)?;
            binding::verify_target(root, &current_root, view, &proof)?
                .into_os_string()
                .into_string()
                .map_err(|_| invalid("宿主路径不是有效 UTF-8"))
        })()
        .map_err(|error| {
            if create {
                io::Error::new(
                    io::ErrorKind::ConnectionAborted,
                    format!("已发布目录但无法复核宿主路径：{error}"),
                )
            } else {
                error
            }
        })?;
        let can_remove = !view.is_empty() && proof.birth.is_some();
        Ok(DirectoryBinding {
            file_path,
            host_path,
            generation: generation.into(),
            can_remove,
            proof,
        })
    }
    pub(crate) fn remove_bound_directory(
        &self,
        path: &str,
        generation: &str,
        proof: &DirectoryProof,
    ) -> io::Result<usize> {
        let conn = self.connect(Some(generation))?;
        if !conn.binding_version()? {
            return Err(unsupported(
                "现有文件执行器不支持按原目录身份清理，请更新运行环境",
            ));
        }
        if let Some(stream) = conn
            .stream
            .lock()
            .map_err(|_| io::Error::other("IPC 锁不可用"))?
            .as_ref()
        {
            stream.set_read_timeout(Some(std::time::Duration::from_secs(65)))?;
        }
        conn.call(
            Request::RemoveBoundDirectory {
                path: path.into(),
                proof: proof.clone(),
            },
            true,
        )
    }
    pub(crate) fn stat(&self, path: &str, generation: &str) -> io::Result<Entry> {
        self.perform(generation, Request::Stat { path: path.into() }, false)
    }
    pub(crate) fn list(
        &self,
        path: &str,
        generation: &str,
        after: Option<&str>,
        limit: usize,
    ) -> io::Result<Vec<Entry>> {
        self.perform(
            generation,
            Request::List {
                path: path.into(),
                after: after.map(str::to_string),
                limit,
            },
            false,
        )
    }
    pub(crate) fn open_read(&self, path: &str, generation: &str) -> io::Result<Reader> {
        let mut conn = self.connect(Some(generation))?;
        let metadata =
            conn.open(self.scoped(Request::OpenRead { path: path.into() }, generation)?)?;
        Ok(Reader {
            conn,
            metadata,
            pos: 0,
        })
    }
    pub(crate) fn begin_write(
        &self,
        path: &str,
        generation: &str,
        mode: WriteMode,
    ) -> io::Result<Writer> {
        let mut conn = self.connect(Some(generation))?;
        conn.open::<()>(self.scoped(
            Request::BeginWrite {
                path: path.into(),
                mode,
            },
            generation,
        )?)?;
        Ok(Writer { conn, done: false })
    }
    pub(crate) fn mkdir(&self, path: &str, generation: &str) -> io::Result<()> {
        self.perform(generation, Request::Mkdir { path: path.into() }, true)
    }
    pub(crate) fn instance_move(
        &self,
        from: &str,
        to: &str,
        generation: &str,
        source: &str,
        target: Option<&str>,
    ) -> io::Result<()> {
        self.perform(
            generation,
            Request::InstanceMove {
                from: from.into(),
                to: to.into(),
                source: source.into(),
                target: target.map(str::to_owned),
            },
            true,
        )
    }
    pub(crate) fn rename(&self, from: &str, to: &str, generation: &str) -> io::Result<()> {
        self.perform(
            generation,
            Request::Rename {
                from: from.into(),
                to: to.into(),
            },
            true,
        )
    }
    pub(crate) fn delete(
        &self,
        path: &str,
        generation: &str,
        directory: bool,
        expected: Option<&str>,
    ) -> io::Result<()> {
        self.perform(
            generation,
            Request::Delete {
                path: path.into(),
                directory,
                expected: expected.map(str::to_string),
            },
            true,
        )
    }
    pub(crate) fn begin_directory(&self, path: &str, generation: &str) -> io::Result<Directory> {
        let mut conn = self.connect(Some(generation))?;
        conn.open::<()>(self.scoped(Request::BeginDirectory { path: path.into() }, generation)?)?;
        Ok(Directory { conn })
    }
    pub(crate) fn begin_import(
        &self,
        path: &str,
        generation: &str,
        parent: &DirectoryProof,
    ) -> io::Result<Directory> {
        let mut conn = self.connect(Some(generation))?;
        conn.open::<()>(Request::BeginImport {
            path: path.into(),
            parent: parent.clone(),
        })
        .map_err(|e| {
            io::Error::new(
                e.kind(),
                format!("启动目录导入失败，请核对文件执行器是否与插件同批更新：{e}"),
            )
        })?;
        Ok(Directory { conn })
    }
    pub(crate) fn clone_version(&self, generation: &str) -> io::Result<bool> {
        self.connect(Some(generation))?
            .version(Request::CloneVersion {})
    }
    pub(crate) fn import_available(&self, generation: &str) -> io::Result<bool> {
        self.connect(Some(generation))?
            .version(Request::ImportVersion {})
    }
}
fn connect_local(path: &str) -> io::Result<UnixStream> {
    let bytes = OsStr::new(path).as_bytes();
    let mut addr: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    if bytes.len() >= addr.sun_path.len() {
        return Err(invalid("socket path is too long"));
    }
    addr.sun_family = libc::AF_UNIX as libc::sa_family_t;
    for (out, byte) in addr.sun_path.iter_mut().zip(bytes) {
        *out = *byte as libc::c_char;
    }
    let fd = unsafe {
        libc::socket(
            libc::AF_UNIX,
            libc::SOCK_STREAM | libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC,
            0,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    let fd = unsafe { OwnedFd::from_raw_fd(fd) };
    let len =
        (std::mem::offset_of!(libc::sockaddr_un, sun_path) + bytes.len() + 1) as libc::socklen_t;
    if unsafe {
        libc::connect(
            fd.as_raw_fd(),
            (&addr as *const libc::sockaddr_un).cast(),
            len,
        )
    } != 0
    {
        return Err(io::Error::last_os_error());
    }
    let stream = UnixStream::from(fd);
    stream.set_nonblocking(false)?;
    Ok(stream)
}

pub(crate) struct Reader {
    conn: Connection,
    metadata: Entry,
    pos: u64,
}
impl Reader {
    pub(crate) fn metadata(&self) -> &Entry {
        &self.metadata
    }
    pub(crate) fn execute_bits(&self) -> io::Result<u32> {
        self.conn
            .call::<u32>(Request::ReadExecuteBits {}, false)
            .map(|bits| bits & 0o111)
    }
}
impl Read for Reader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let size = chunk(buf.len());
        let call = Call::scoped(
            &self.conn.generation,
            Request::Read {
                offset: self.pos,
                size,
            },
        );
        let n = self.conn.transaction(false, |stream| {
            send(stream, &call)?;
            receive_read(stream, self.conn.binary, buf)
        })?;
        self.pos = self
            .pos
            .checked_add(n as u64)
            .ok_or_else(|| invalid("read offset overflow"))?;
        Ok(n)
    }
}
impl Seek for Reader {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        self.pos = match pos {
            SeekFrom::Start(n) => Some(n),
            SeekFrom::Current(n) => self.pos.checked_add_signed(n),
            SeekFrom::End(n) => self.metadata.size.checked_add_signed(n),
        }
        .ok_or_else(|| invalid("invalid seek offset"))?;
        Ok(self.pos)
    }
}

pub(crate) struct Writer {
    conn: Connection,
    done: bool,
}
impl Writer {
    pub(crate) fn commit(mut self) -> io::Result<Entry> {
        self.done = true;
        self.conn.call(Request::Commit, true)
    }
    pub(crate) fn commit_before(mut self, unix_ms: u64) -> io::Result<Entry> {
        self.done = true;
        self.conn.call(Request::CommitBefore { unix_ms }, true)
    }
    pub(crate) fn abort(mut self) -> io::Result<()> {
        self.done = true;
        self.conn.call(Request::Abort, false)
    }
}
impl Drop for Writer {
    fn drop(&mut self) {
        if !self.done && Arc::strong_count(&self.conn.stream) > 1 {
            let _ = self.conn.call::<()>(Request::Abort, false);
        }
    }
}
impl Write for Writer {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let n = chunk(buf.len());
        if n == 0 {
            return Ok(0);
        }
        self.conn.transaction::<()>(false, |stream| {
            write_chunk(stream, &self.conn.generation, self.conn.binary, &buf[..n])?;
            receive(stream)
        })?;
        Ok(n)
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

pub(crate) struct Directory {
    conn: Connection,
}
impl Directory {
    pub(crate) fn commit_inheriting(self, reference: &str) -> io::Result<()> {
        if Arc::strong_count(&self.conn.stream) != 1 {
            return Err(invalid("active staged writer"));
        }
        if let Some(s) = self
            .conn
            .stream
            .lock()
            .map_err(|_| io::Error::other("IPC 锁不可用"))?
            .as_ref()
        {
            s.set_read_timeout(Some(std::time::Duration::from_secs(300)))?;
        }
        self.conn.call(
            Request::CommitInheriting {
                reference: reference.into(),
            },
            true,
        )
    }
    pub(crate) fn mkdir(&self, relative: &str) -> io::Result<()> {
        self.conn.call(
            Request::StageMkdir {
                path: relative.into(),
            },
            false,
        )
    }
    pub(crate) fn begin_write(&self, relative: &str) -> io::Result<Writer> {
        self.open_writer(Request::StageBeginWrite {
            path: relative.into(),
        })
    }
    pub(crate) fn begin_executable(&self, relative: &str, mode: u32) -> io::Result<Writer> {
        self.open_writer(Request::StageBeginWriteMode {
            path: relative.into(),
            mode,
        })
    }
    fn open_writer(&self, request: Request) -> io::Result<Writer> {
        self.conn.call::<()>(request, false)?;
        Ok(Writer {
            conn: self.conn.clone(),
            done: false,
        })
    }
    pub(crate) fn publish_child(&mut self, relative: &str) -> io::Result<()> {
        self.conn.call(
            Request::StagePublishChild {
                path: relative.into(),
            },
            true,
        )
    }
    pub(crate) fn proof(&self) -> io::Result<DirectoryProof> {
        self.conn.call(Request::StageProof {}, false)
    }
    pub(crate) fn commit(self) -> io::Result<()> {
        if Arc::strong_count(&self.conn.stream) != 1 {
            return Err(invalid("active staged writer"));
        }
        self.conn.call(Request::Commit, true)
    }
    pub(crate) fn abort(self) -> io::Result<()> {
        if Arc::strong_count(&self.conn.stream) != 1 {
            return Err(invalid("active staged writer"));
        }
        self.conn.call(Request::Abort, false)
    }
}

#[cfg(feature = "test-executor")]
struct Fixture {
    root: super::root::Root,
    path: String,
    lock: Mutex<()>,
}
#[cfg(feature = "test-executor")]
impl crate::Access {
    /// Run the normal IPC protocol against an isolated temporary directory in tests.
    #[doc(hidden)]
    pub fn test_executor(dir: &std::path::Path) -> io::Result<Self> {
        use std::os::unix::fs::DirBuilderExt;
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(dir.join(".stage"))?;
        let root = super::root::Root::new(std::fs::File::open(dir)?, ".stage".into(), unsafe {
            libc::geteuid()
        })?;
        let fixture = Fixture {
            root,
            path: dir.to_string_lossy().into(),
            lock: Mutex::new(()),
        };
        Ok(Self(
            Client {
                id: String::new(),
                instance: None,
                fixture: Some(Arc::new(fixture)),
            },
            Default::default(),
        ))
    }
}
