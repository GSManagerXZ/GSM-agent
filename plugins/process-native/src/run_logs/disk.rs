//! 专用目录内的固定格式；只按实际文件长度计费，不跟随链接或认领未验证的文件。

use super::*;
use sha2::{Digest, Sha256};
use std::{
    fs::{File, OpenOptions},
    io::{Seek, SeekFrom, Write},
    path::PathBuf,
};

const MAGIC: &[u8; 8] = b"GSMLOG01";
pub(super) const MARKER: &str = "gsm-run-logs-v1";
pub(super) const MARKER_LEN: usize = 8 + 16;
const HEADER: usize = 8 + 16 + 16 + 16 + 8;
const DIGEST: usize = 32;
const SLOT: usize = 8 + 8 + 8 + 8 + 1 + DIGEST;
pub(super) const META_LEN: u64 = (HEADER + SLOT * 2) as u64;
pub(super) const MAX_SEGMENT: u64 = (HEADER + BATCH * (21 + CHUNK) + DIGEST) as u64;

#[derive(Clone, Copy)]
pub(super) enum Blob {
    Meta,
    Segment(u64),
}

pub(super) struct Record {
    pub len: u64,
    id: FileId,
}

pub(super) struct Disk {
    root: PathBuf,
    root_id: FileId,
    parent_id: FileId,
    marker_id: FileId,
    token: [u8; 16],
}

pub(super) fn blob_name(key: Key, blob: Blob) -> String {
    let tail = match blob {
        Blob::Meta => "0".into(),
        Blob::Segment(order) => order.to_string(),
    };
    format!("run-{}-{}-{tail}", key.0.simple(), key.1.simple())
}

pub(super) fn parse_name(name: &str) -> Option<(Key, Blob)> {
    let mut parts = name.strip_prefix("run-")?.split('-');
    let key = (
        Uuid::parse_str(parts.next()?).ok()?,
        Uuid::parse_str(parts.next()?).ok()?,
    );
    let n: u64 = parts.next()?.parse().ok()?;
    let blob = if n == 0 { Blob::Meta } else { Blob::Segment(n) };
    (parts.next().is_none() && blob_name(key, blob) == name).then_some((key, blob))
}

fn invalid() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "运行日志路径或记录身份无效")
}

impl Disk {
    pub fn open(root: &Path) -> io::Result<Self> {
        let parent_id = dir_id(root.parent().ok_or_else(invalid)?, false)?;
        let builder = fs::DirBuilder::new();
        #[cfg(unix)]
        let builder = {
            use std::os::unix::fs::DirBuilderExt;
            let mut builder = builder;
            builder.mode(0o700);
            builder
        };
        match builder.create(root) {
            Ok(()) => (),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => (),
            Err(e) => return Err(e),
        }
        let root_id = dir_id(root, true)?;
        let marker = root.join(MARKER);
        if matches!(fs::symlink_metadata(&marker), Err(e) if e.kind() == io::ErrorKind::NotFound) {
            // 从不把已有内容的目录初始化成日志目录。
            if fs::read_dir(root)?.next().is_some() {
                return Err(invalid());
            }
            let mut file = create(&marker)?;
            let mut header = Vec::from(*MAGIC);
            header.extend_from_slice(Uuid::new_v4().as_bytes());
            if let Err(e) = file.write_all(&header).and_then(|()| file.sync_all()) {
                let _ = remove_new(&marker, file);
                return Err(e);
            }
        }
        let (mut file, record) = open_file(&marker, false)?;
        let mut header = [0; MARKER_LEN];
        if record.len != MARKER_LEN as u64 {
            return Err(invalid());
        }
        file.read_exact(&mut header)?;
        if &header[..8] != MAGIC {
            return Err(invalid());
        }
        Ok(Self {
            root: root.to_owned(),
            root_id,
            parent_id,
            marker_id: record.id,
            token: header[8..].try_into().unwrap(),
        })
    }

    fn check_root(&self) -> io::Result<()> {
        let parent = self.root.parent().ok_or_else(invalid)?;
        if dir_id(parent, false).map_err(|_| invalid())? != self.parent_id
            || dir_id(&self.root, true).map_err(|_| invalid())? != self.root_id
        {
            return Err(invalid());
        }
        let (_, marker) = open_file(&self.root.join(MARKER), false).map_err(|_| invalid())?;
        if marker.id != self.marker_id || marker.len != MARKER_LEN as u64 {
            return Err(invalid());
        }
        Ok(())
    }

    pub fn entries(&self) -> io::Result<fs::ReadDir> {
        self.check_root()?;
        fs::read_dir(&self.root)
    }

    fn header(&self, key: Key, blob: Blob) -> Vec<u8> {
        let mut bytes = Vec::from(*MAGIC);
        bytes.extend_from_slice(&self.token);
        bytes.extend_from_slice(key.0.as_bytes());
        bytes.extend_from_slice(key.1.as_bytes());
        bytes.extend_from_slice(
            &match blob {
                Blob::Meta => 0,
                Blob::Segment(n) => n,
            }
            .to_le_bytes(),
        );
        bytes
    }

    fn open_blob(
        &self,
        key: Key,
        blob: Blob,
        expected: Option<&Record>,
        write: bool,
    ) -> io::Result<(File, Record)> {
        self.check_root()?;
        let (mut file, record) = open_file(&self.root.join(blob_name(key, blob)), write)?;
        if expected.is_some_and(|previous| previous.id != record.id || previous.len != record.len) {
            return Err(invalid());
        }
        let mut header = [0; HEADER];
        file.read_exact(&mut header)?;
        if header.as_slice() != self.header(key, blob) {
            return Err(invalid());
        }
        Ok((file, record))
    }

    fn write_new(&self, key: Key, blob: Blob, bytes: &[u8]) -> io::Result<Record> {
        self.check_root()?;
        let path = self.root.join(blob_name(key, blob));
        let mut file = create(&path)?;
        if let Err(e) = file.write_all(bytes).and_then(|()| file.sync_data()) {
            return match remove_new(&path, file) {
                Ok(()) => Err(e),
                Err(cleanup) => Err(io::Error::other(format!(
                    "{e}；日志临时记录无法撤回：{cleanup}"
                ))),
            };
        }
        let (id, links) = file_id(&file)?;
        if links != 1 {
            return Err(invalid());
        }
        Ok(Record {
            id,
            len: file.metadata()?.len(),
        })
    }

    // 只有完整归属头匹配，才保留文件身份用于稍后清理；不能凭文件名认领。
    pub fn owned_residual(&self, key: Key, blob: Blob) -> io::Result<Record> {
        self.open_blob(key, blob, None, false)
            .map(|(_, record)| record)
    }

    #[cfg(test)]
    pub fn write_torn_prefix(&self, key: Key, blob: Blob) -> io::Result<Record> {
        self.write_new(key, blob, &self.header(key, blob))
    }

    pub fn create_meta(&self, key: Key, snapshot: Snapshot) -> io::Result<Record> {
        let mut bytes = self.header(key, Blob::Meta);
        bytes.extend_from_slice(&encode_slot(&bytes, 1, snapshot));
        bytes.resize(META_LEN as usize, 0);
        self.write_new(key, Blob::Meta, &bytes)
    }

    pub fn read_meta(&self, key: Key) -> io::Result<(Record, u64, Snapshot)> {
        let (mut file, record) = self.open_blob(key, Blob::Meta, None, false)?;
        if record.len != META_LEN {
            return Err(invalid());
        }
        let mut slots = [0; SLOT * 2];
        file.read_exact(&mut slots)?;
        let header = self.header(key, Blob::Meta);
        let (version, state) = slots
            .chunks_exact(SLOT)
            .filter_map(|slot| decode_slot(&header, slot))
            .max_by_key(|(seq, _)| *seq)
            .ok_or_else(invalid)?;
        Ok((record, version, state))
    }

    pub fn checkpoint(
        &self,
        key: Key,
        record: &Record,
        version: u64,
        state: Snapshot,
    ) -> io::Result<()> {
        let (mut file, _) = self.open_blob(key, Blob::Meta, Some(record), true)?;
        let slot = ((version - 1) % 2) as usize;
        file.seek(SeekFrom::Start((HEADER + slot * SLOT) as u64))?;
        file.write_all(&encode_slot(&self.header(key, Blob::Meta), version, state))?;
        file.sync_data()
    }

    pub fn segment_len(batch: &[Captured]) -> u64 {
        (HEADER
            + DIGEST
            + batch
                .iter()
                .map(|chunk| 21 + chunk.bytes.len())
                .sum::<usize>()) as u64
    }

    pub fn write_segment(&self, key: Key, order: u64, batch: &[Captured]) -> io::Result<Record> {
        let blob = Blob::Segment(order);
        let mut bytes = self.header(key, blob);
        for chunk in batch {
            bytes.extend_from_slice(&chunk.sequence.to_le_bytes());
            bytes.extend_from_slice(&chunk.at_ms.to_le_bytes());
            bytes.push(match chunk.stream {
                Stream::Stdout => 0,
                Stream::Stderr => 1,
            });
            bytes.extend_from_slice(&(chunk.bytes.len() as u32).to_le_bytes());
            bytes.extend_from_slice(&chunk.bytes);
        }
        bytes.extend_from_slice(&Sha256::digest(&bytes));
        self.write_new(key, blob, &bytes)
    }

    pub fn read_segment(
        &self,
        key: Key,
        order: u64,
        expected: Option<&Record>,
    ) -> io::Result<(Record, Vec<Captured>)> {
        let (mut file, record) = self.open_blob(key, Blob::Segment(order), expected, false)?;
        if !(HEADER as u64 + DIGEST as u64 + 22..=MAX_SEGMENT).contains(&record.len) {
            return Err(invalid());
        }
        let mut bytes = self.header(key, Blob::Segment(order));
        bytes.resize(record.len as usize, 0);
        file.read_exact(&mut bytes[HEADER..])?;
        let end = bytes.len() - DIGEST;
        if Sha256::digest(&bytes[..end])[..] != bytes[end..] {
            return Err(invalid());
        }
        let mut chunks = Vec::new();
        let mut slice = &bytes[HEADER..end];
        let mut last = 0;
        while !slice.is_empty() {
            if slice.len() < 21 || chunks.len() == BATCH {
                return Err(invalid());
            }
            let sequence = num(&slice[..8]);
            let at_ms = num(&slice[8..16]);
            let stream = match slice[16] {
                0 => Stream::Stdout,
                1 => Stream::Stderr,
                _ => return Err(invalid()),
            };
            let len = u32::from_le_bytes(slice[17..21].try_into().unwrap()) as usize;
            if sequence <= last || !(1..=CHUNK).contains(&len) || slice.len() < 21 + len {
                return Err(invalid());
            }
            last = sequence;
            chunks.push(Captured {
                sequence,
                at_ms,
                stream,
                bytes: slice[21..21 + len].to_vec(),
            });
            slice = &slice[21 + len..];
        }
        Ok((record, chunks))
    }

    pub fn remove(&self, key: Key, blob: Blob, record: &Record) -> io::Result<()> {
        // 按当前句柄重验身份，不会用一个旧索引删除后来放在同名下的文件。
        let (file, _) = self.open_blob(key, blob, Some(record), false)?;
        remove_new(&self.root.join(blob_name(key, blob)), file)
    }
}

fn num(bytes: &[u8]) -> u64 {
    u64::from_le_bytes(bytes.try_into().unwrap())
}

fn encode_slot(header: &[u8], version: u64, state: Snapshot) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(SLOT);
    for n in [
        version,
        state.sequence,
        state.dropped,
        state.exit.unwrap_or_default(),
    ] {
        bytes.extend(n.to_le_bytes());
    }
    bytes.push(
        u8::from(state.exit.is_some()) | u8::from(state.complete) << 1 | u8::from(state.fault) << 2,
    );
    let mut hash = Sha256::new();
    hash.update(header);
    hash.update(&bytes);
    bytes.extend_from_slice(&hash.finalize());
    bytes
}

fn decode_slot(header: &[u8], slot: &[u8]) -> Option<(u64, Snapshot)> {
    let version = num(&slot[..8]);
    let flags = slot[32];
    if version == 0 || flags > 7 {
        return None;
    }
    let state = Snapshot {
        sequence: num(&slot[8..16]),
        dropped: num(&slot[16..24]),
        exit: (flags & 1 != 0).then(|| num(&slot[24..32])),
        complete: flags & 2 != 0,
        fault: flags & 4 != 0,
    };
    (encode_slot(header, version, state) == slot).then_some((version, state))
}

#[derive(Eq, PartialEq)]
struct FileId(u64, u64);

#[cfg(unix)]
fn file_id(file: &File) -> io::Result<(FileId, u64)> {
    use std::os::unix::fs::MetadataExt;
    let m = file.metadata()?;
    Ok((FileId(m.dev(), m.ino()), m.nlink()))
}

#[cfg(windows)]
fn file_id(file: &File) -> io::Result<(FileId, u64)> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle,
    };
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok((
        FileId(
            u64::from(info.dwVolumeSerialNumber),
            u64::from(info.nFileIndexHigh) << 32 | u64::from(info.nFileIndexLow),
        ),
        u64::from(info.nNumberOfLinks),
    ))
}

fn regular(meta: &fs::Metadata) -> bool {
    meta.is_file() && !redirected(meta)
}

fn redirected(meta: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
        meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
    }
    #[cfg(unix)]
    {
        meta.file_type().is_symlink()
    }
}

fn dir_id(path: &Path, _private: bool) -> io::Result<FileId> {
    let listed = fs::symlink_metadata(path)?;
    if !listed.is_dir() || redirected(&listed) {
        return Err(invalid());
    }
    let mut opts = OpenOptions::new();
    opts.read(true);
    direct(&mut opts, true);
    let file = opts.open(path)?;
    let meta = file.metadata()?;
    if !meta.is_dir() || redirected(&meta) {
        return Err(invalid());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if _private && (meta.mode() & 0o077 != 0 || meta.uid() != unsafe { libc::geteuid() }) {
            return Err(invalid());
        }
    }
    file_id(&file).map(|(id, _)| id)
}

fn direct(options: &mut OpenOptions, dir: bool) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // NONBLOCK 避免打开时同名普通文件被外部换成 FIFO 后阻塞。
        options.mode(0o600).custom_flags(
            libc::O_NOFOLLOW | libc::O_NONBLOCK | if dir { libc::O_DIRECTORY } else { 0 },
        );
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
        };
        options.custom_flags(
            FILE_FLAG_OPEN_REPARSE_POINT | if dir { FILE_FLAG_BACKUP_SEMANTICS } else { 0 },
        );
    }
}

fn open_file(path: &Path, write: bool) -> io::Result<(File, Record)> {
    if !regular(&fs::symlink_metadata(path)?) {
        return Err(invalid());
    }
    let mut opts = OpenOptions::new();
    opts.read(true).write(write);
    direct(&mut opts, false);
    let file = opts.open(path)?;
    let meta = file.metadata()?;
    let (id, links) = file_id(&file)?;
    if !regular(&meta) || links != 1 {
        return Err(invalid());
    }
    Ok((
        file,
        Record {
            id,
            len: meta.len(),
        },
    ))
}

fn create(path: &Path) -> io::Result<File> {
    let mut opts = OpenOptions::new();
    opts.read(true).write(true).create_new(true);
    direct(&mut opts, false);
    opts.open(path)
}

#[cfg(unix)]
fn remove_new(path: &Path, created: File) -> io::Result<()> {
    let (id, links) = file_id(&created)?;
    let (_current, check) = open_file(path, false)?;
    if id != check.id || links != 1 {
        return Err(invalid());
    }
    fs::remove_file(path)
}

#[cfg(windows)]
fn remove_new(path: &Path, created: File) -> io::Result<()> {
    use std::os::windows::{fs::OpenOptionsExt, io::AsRawHandle};
    use windows_sys::Win32::{
        Foundation::GENERIC_READ,
        Storage::FileSystem::{
            DELETE, FILE_DISPOSITION_INFO, FileDispositionInfo, SetFileInformationByHandle,
        },
    };
    let (id, links) = file_id(&created)?;
    let mut opts = OpenOptions::new();
    opts.access_mode(GENERIC_READ | DELETE);
    direct(&mut opts, false);
    let current = opts.open(path)?;
    let (check, current_links) = file_id(&current)?;
    if id != check || links != 1 || current_links != 1 || !regular(&current.metadata()?) {
        return Err(invalid());
    }
    // 删除已确认身份的句柄，不按名称再次打开目标。
    let info = FILE_DISPOSITION_INFO { DeleteFile: true };
    let result = unsafe {
        SetFileInformationByHandle(
            current.as_raw_handle(),
            FileDispositionInfo,
            (&raw const info).cast(),
            std::mem::size_of_val(&info) as u32,
        )
    };
    if result == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}
