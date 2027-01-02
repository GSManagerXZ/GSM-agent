use crate::{CHUNK_SIZE, DirectoryProof, Entry, WriteMode, invalid};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::io::{self, Read, Write};
#[cfg(target_os = "linux")]
use std::{
    os::{fd::AsRawFd, unix::net::UnixStream},
    time::Duration,
};

#[cfg(target_os = "linux")]
pub(super) const TIMEOUT: Duration = Duration::from_secs(3);
const FRAME: usize = 4 * 1024 * 1024;
pub(super) const BODY_VERSION: u8 = 1;

#[derive(Serialize, Deserialize)]
pub(super) enum Request {
    Generation {},
    DirectoryBindingVersion {},
    InstanceVersion {},
    InstanceBatchVersion {},
    MetadataVersion {},
    MetadataPage {
        path: String,
        offset: i64,
    },
    InstanceMove {
        from: String,
        to: String,
        source: String,
        target: Option<String>,
    },
    IdentityPublishVersion {},
    InstanceProof {
        path: String,
    },
    MoveDirectory {
        from: String,
        to: String,
        expected: DirectoryProof,
    },
    CommitInheriting {
        reference: String,
    },
    Instance {
        root: String,
        proof: DirectoryProof,
        request: Box<Request>,
    },
    DirectoryProof {
        path: String,
    },
    CreateBoundDirectory {
        path: String,
        parent: DirectoryProof,
    },
    RemoveBoundDirectory {
        path: String,
        proof: DirectoryProof,
    },
    Stat {
        path: String,
    },
    List {
        path: String,
        after: Option<String>,
        limit: usize,
    },
    OpenRead {
        path: String,
    },
    Read {
        offset: u64,
        size: usize,
    },
    BeginWrite {
        path: String,
        mode: WriteMode,
    },
    Write {
        data: Vec<u8>,
    },
    WriteBinary {
        size: usize,
    },
    Mkdir {
        path: String,
    },
    Rename {
        from: String,
        to: String,
    },
    Delete {
        path: String,
        directory: bool,
        expected: Option<String>,
    },
    BeginDirectory {
        path: String,
    },
    BeginImport {
        path: String,
        parent: DirectoryProof,
    },
    StageMkdir {
        path: String,
    },
    StageBeginWrite {
        path: String,
    },
    StagePublishChild {
        path: String,
    },
    StageProof {},
    ImportVersion {},
    ReadExecuteBits {},
    CloneVersion {},
    CloneBegin {
        source: String,
        target: String,
        expected: Option<DirectoryProof>,
    },
    CloneList {
        #[serde(default)]
        exclude_top_level: Vec<String>,
        path: String,
        after: Option<String>,
        limit: usize,
    },
    OpenReadClone {
        path: String,
    },
    CloneStat {
        path: String,
    },
    StageMkdirMode {
        path: String,
        mode: u32,
    },
    StageBeginWriteMode {
        path: String,
        mode: u32,
    },
    StageSymlink {
        path: String,
        link: String,
    },
    StageChmod {
        path: String,
        mode: u32,
    },
    CommitCloneInheriting {},
    Commit,
    CommitBefore {
        unix_ms: u64,
    },
    Abort,
}

#[derive(Serialize, Deserialize)]
pub(super) struct Scoped {
    pub generation: String,
    pub request: Request,
    // 仅开流帧携带；旧执行器忽略未知字段并按原格式应答。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub body_version: Option<u8>,
}
#[derive(Serialize, Deserialize)]
#[serde(untagged)]
pub(super) enum Call {
    Probe(Request),
    Scoped(Scoped),
}

impl Call {
    pub fn scoped(generation: &str, request: Request) -> Self {
        Self::Scoped(Scoped {
            generation: generation.into(),
            request,
            body_version: None,
        })
    }
}

#[derive(Serialize, Deserialize)]
#[serde(untagged)]
pub(super) enum Opened<T> {
    Negotiated(u8, T),
    Legacy(T),
}

#[derive(Serialize, Deserialize)]
#[serde(untagged)]
pub(super) enum Value {
    MetadataPage(crate::MetadataPage),
    Entry(Entry),
    ExecuteBits(u32),
    Entries(Vec<Entry>),
    Text(String),
    Proof(DirectoryProof),
    Removed(usize),
    Bytes(Vec<u8>),
    CloneBegin(crate::clone::CloneBeginInfo),
    CloneNodes(Vec<crate::clone::CloneNode>),
    Unit(()),
}

#[derive(Serialize, Deserialize)]
pub(super) struct Failure {
    kind: String,
    message: String,
}
impl From<io::Error> for Failure {
    fn from(e: io::Error) -> Self {
        Self {
            kind: format!("{:?}", e.kind()),
            message: e.to_string(),
        }
    }
}
impl From<Failure> for io::Error {
    fn from(e: Failure) -> Self {
        use io::ErrorKind::*;
        let kind = match e.kind.as_str() {
            "PermissionDenied" => PermissionDenied,
            "NotFound" => NotFound,
            "AlreadyExists" => AlreadyExists,
            "InvalidInput" => InvalidInput,
            "InvalidData" => InvalidData,
            "Unsupported" => Unsupported,
            "ConnectionAborted" => ConnectionAborted,
            "DirectoryNotEmpty" => DirectoryNotEmpty,
            "NotADirectory" => NotADirectory,
            "IsADirectory" => IsADirectory,
            "CrossesDevices" => CrossesDevices,
            "StorageFull" => StorageFull,
            "ReadOnlyFilesystem" => ReadOnlyFilesystem,
            // B8：EDQUOT/EFBIG 在执行器侧是发布前的明确失败，必须保持
            // 原始错误种类往返，插件才能在暂存清理成功后返回确定失败。
            "QuotaExceeded" => QuotaExceeded,
            "FileTooLarge" => FileTooLarge,
            "WouldBlock" => WouldBlock,
            "TimedOut" => TimedOut,
            _ => Other,
        };
        io::Error::new(kind, e.message)
    }
}
pub(super) type Reply = Result<Value, Failure>;

pub(super) fn send<T: Serialize>(stream: &mut impl Write, value: &T) -> io::Result<()> {
    let bytes = serde_json::to_vec(value).map_err(io::Error::other)?;
    if bytes.len() > FRAME {
        return Err(invalid("oversized IPC frame"));
    }
    stream.write_all(&(bytes.len() as u32).to_be_bytes())?;
    stream.write_all(&bytes)
}
pub(super) fn receive<T: DeserializeOwned>(stream: &mut impl Read) -> io::Result<T> {
    let mut count = [0; 4];
    stream.read_exact(&mut count)?;
    let n = u32::from_be_bytes(count) as usize;
    if n == 0 || n > FRAME {
        return Err(invalid("invalid IPC frame size"));
    }
    let mut data = vec![0; n];
    stream.read_exact(&mut data)?;
    serde_json::from_slice(&data).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}
#[cfg(target_os = "linux")]
pub(super) fn options(stream: &UnixStream) -> io::Result<()> {
    stream.set_read_timeout(Some(TIMEOUT))?;
    stream.set_write_timeout(Some(TIMEOUT))
}
#[cfg(target_os = "linux")]
pub(super) fn peer_uid(stream: &UnixStream) -> io::Result<u32> {
    let mut cred = libc::ucred {
        pid: 0,
        uid: 0,
        gid: 0,
    };
    let mut size = size_of::<libc::ucred>() as libc::socklen_t;
    let rc = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&mut cred as *mut libc::ucred).cast(),
            &mut size,
        )
    };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    if size as usize != size_of::<libc::ucred>() || cred.pid <= 0 {
        return Err(crate::denied("unavailable peer identity"));
    }
    Ok(cred.uid)
}
#[cfg(target_os = "linux")]
pub(super) fn request<T: DeserializeOwned>(
    stream: &mut (impl Read + Write),
    call: &Call,
) -> io::Result<Result<T, Failure>> {
    send(stream, call)?;
    receive(stream)
}
pub(super) fn chunk(n: usize) -> usize {
    n.min(CHUNK_SIZE)
}

pub(super) fn write_chunk(
    out: &mut impl Write,
    generation: &str,
    binary: bool,
    data: &[u8],
) -> io::Result<()> {
    let size = data.len();
    if size == 0 || size > CHUNK_SIZE {
        return Err(invalid("文件写入块长度无效，已停止传输"));
    }
    if binary {
        send(
            out,
            &Call::scoped(generation, Request::WriteBinary { size }),
        )?;
        out.write_all(data)
    } else {
        send(
            out,
            &Call::scoped(
                generation,
                Request::Write {
                    data: data.to_vec(),
                },
            ),
        )
    }
}

pub(super) fn receive_write(input: &mut impl Read, size: usize) -> io::Result<Request> {
    if size == 0 || size > CHUNK_SIZE {
        return Err(invalid("文件执行器收到无效的写入块长度，已停止传输"));
    }
    let mut data = vec![0; size];
    input.read_exact(&mut data)?;
    Ok(Request::Write { data })
}

pub(super) fn send_reply(out: &mut impl Write, binary: bool, reply: Reply) -> io::Result<()> {
    if binary && let Ok(Value::Bytes(bytes)) = &reply {
        send(out, &Result::<_, Failure>::Ok(bytes.len()))?;
        return out.write_all(bytes);
    }
    send(out, &reply)
}

pub(super) fn receive_read(
    input: &mut impl Read,
    binary: bool,
    buf: &mut [u8],
) -> io::Result<Result<usize, Failure>> {
    let limit = chunk(buf.len());
    let bad_size = || invalid("文件执行器返回的正文超出请求长度，已停止传输");
    if binary {
        let n = match receive::<Result<usize, Failure>>(input)? {
            Ok(n) if n <= limit => n,
            Ok(_) => return Err(bad_size()),
            Err(error) => return Ok(Err(error)),
        };
        input.read_exact(&mut buf[..n])?;
        Ok(Ok(n))
    } else {
        match receive::<Result<Vec<u8>, Failure>>(input)? {
            Ok(bytes) if bytes.len() <= limit => {
                buf[..bytes.len()].copy_from_slice(&bytes);
                Ok(Ok(bytes.len()))
            }
            Ok(_) => Err(bad_size()),
            Err(error) => Ok(Err(error)),
        }
    }
}

#[cfg(test)]
#[path = "wire_tests.rs"]
mod tests;
