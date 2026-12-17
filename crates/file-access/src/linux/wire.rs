use crate::{CHUNK_SIZE, DirectoryProof, Entry, WriteMode, invalid};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::{
    io::{self, Read, Write},
    os::{fd::AsRawFd, unix::net::UnixStream},
    time::Duration,
};

pub(super) const TIMEOUT: Duration = Duration::from_secs(3);
const FRAME: usize = 4 * 1024 * 1024;

#[derive(Serialize, Deserialize)]
pub(super) enum Request {
    Generation {},
    DirectoryBindingVersion {},
    InstanceVersion {},
    InstanceBatchVersion {},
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
}
#[derive(Serialize, Deserialize)]
#[serde(untagged)]
pub(super) enum Call {
    Probe(Request),
    Scoped(Scoped),
}

#[derive(Serialize, Deserialize)]
#[serde(untagged)]
pub(super) enum Value {
    Entry(Entry),
    Entries(Vec<Entry>),
    Text(String),
    Proof(DirectoryProof),
    Removed(usize),
    Bytes(Vec<u8>),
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
            "WouldBlock" => WouldBlock,
            "TimedOut" => TimedOut,
            _ => Other,
        };
        io::Error::new(kind, e.message)
    }
}
pub(super) type Reply = Result<Value, Failure>;

pub(super) fn send<T: Serialize>(stream: &mut UnixStream, value: &T) -> io::Result<()> {
    let bytes = serde_json::to_vec(value).map_err(io::Error::other)?;
    if bytes.len() > FRAME {
        return Err(invalid("oversized IPC frame"));
    }
    stream.write_all(&(bytes.len() as u32).to_be_bytes())?;
    stream.write_all(&bytes)
}
pub(super) fn receive<T: DeserializeOwned>(stream: &mut UnixStream) -> io::Result<T> {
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
pub(super) fn options(stream: &UnixStream) -> io::Result<()> {
    stream.set_read_timeout(Some(TIMEOUT))?;
    stream.set_write_timeout(Some(TIMEOUT))
}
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
pub(super) fn request<T: DeserializeOwned>(
    stream: &mut UnixStream,
    call: &Call,
) -> io::Result<Result<T, Failure>> {
    send(stream, call)?;
    receive(stream)
}
pub(super) fn chunk(n: usize) -> usize {
    n.min(CHUNK_SIZE)
}
