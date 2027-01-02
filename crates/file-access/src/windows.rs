use super::*;
mod binding;
mod relative;
pub(super) use relative::CloneStage;
pub(crate) use relative::{clear_host_directory, host_directory_proof};
use std::{
    fs::{self, File},
    os::windows::{
        ffi::OsStrExt,
        fs::{MetadataExt, OpenOptionsExt},
        io::AsRawHandle,
    },
    path::{Component, Path, PathBuf},
    sync::Arc,
};
use tempfile::NamedTempFile;

const REPARSE: u32 = 0x400;
static PUBLISH: std::sync::Mutex<()> = std::sync::Mutex::new(());
const BACKUP: u32 = 0x02000000;
const NOFOLLOW: u32 = 0x00200000;

#[derive(Clone)]
pub(super) struct Client {
    generation: Arc<str>,
    recursive: bool,
    instance: Option<relative::Instance>,
}
impl Client {
    pub(super) fn from_env() -> io::Result<Self> {
        Self::for_node(&std::env::var("GSM_FILE_NODE_ID").unwrap_or_default())
    }
    pub(super) fn for_node(node_id: &str) -> io::Result<Self> {
        Ok(Self {
            generation: format!("windows:{node_id}").into(),
            recursive: false,
            instance: None,
        })
    }
    pub(super) fn recursive(&self) -> Self {
        Self {
            recursive: true,
            ..self.clone()
        }
    }
    pub(super) fn generation(&self) -> io::Result<String> {
        Ok(self.generation.to_string())
    }
    pub(super) fn instance_available(&self, generation: &str) -> io::Result<bool> {
        self.check(generation)?;
        Ok(true)
    }
    pub(super) fn instance_batch_available(&self, generation: &str) -> io::Result<bool> {
        self.instance_available(generation)
    }
    pub(super) fn instance(&self, scope: &DirectoryBinding) -> io::Result<Self> {
        self.check(&scope.generation)?;
        Ok(Self {
            instance: Some(relative::Instance::new(scope)?),
            ..self.clone()
        })
    }
    pub(super) fn is_instance(&self) -> bool {
        self.instance.is_some()
    }
    fn check(&self, generation: &str) -> io::Result<()> {
        if generation != &*self.generation {
            return Err(denied("authorization generation changed"));
        }
        Ok(())
    }
    pub(super) fn bind_directory(
        &self,
        path: &str,
        generation: &str,
        create: bool,
        _host_view: bool,
    ) -> io::Result<DirectoryBinding> {
        self.check(generation)?;
        relative::bind_directory(path_arg(path)?, generation, create)
    }
    pub(super) fn bound_cleanup_available(&self, generation: &str) -> io::Result<bool> {
        self.check(generation)?;
        Ok(true)
    }
    pub(super) fn remove_bound_directory(
        &self,
        path: &str,
        generation: &str,
        proof: &DirectoryProof,
    ) -> io::Result<usize> {
        self.check(generation)?;
        let _guard = PUBLISH
            .lock()
            .map_err(|_| io::Error::other("文件发布锁不可用"))?;
        relative::remove_bound_directory(path_arg(path)?, proof)
    }
    pub(super) fn stat(&self, path: &str, generation: &str) -> io::Result<Entry> {
        self.check(generation)?;
        if let Some(instance) = &self.instance {
            return instance.stat(path);
        }
        if self.recursive {
            return relative::stat(path_arg(path)?);
        }
        inspect(path_arg(path)?, true)
    }
    pub(super) fn list(
        &self,
        path: &str,
        generation: &str,
        after: Option<&str>,
        limit: usize,
    ) -> io::Result<Vec<Entry>> {
        self.check(generation)?;
        if let Some(instance) = &self.instance {
            return instance.list(path, after, limit);
        }
        if self.recursive {
            return relative::list(path_arg(path)?, after, limit);
        }
        let mut page = std::collections::BTreeMap::new();
        for item in fs::read_dir(path_arg(path)?)? {
            let item = item?;
            let name = item
                .file_name()
                .into_string()
                .map_err(|_| invalid("directory entry is not valid Unicode"))?;
            if after.is_some_and(|v| name.as_str() <= v) {
                continue;
            }
            if page.len() == limit && page.last_key_value().is_some_and(|(last, _)| &name >= last) {
                continue;
            }
            page.insert(name, item.path());
            if page.len() > limit {
                page.pop_last();
            }
        }
        page.values().map(|p| inspect(p, true)).collect()
    }
    pub(super) fn metadata_page(
        &self,
        path: &str,
        generation: &str,
        cursor: &mut MetadataCursor,
    ) -> io::Result<MetadataPage> {
        self.check(generation)?;
        self.instance
            .as_ref()
            .ok_or_else(changed)?
            .metadata_page(path, cursor)
    }
    pub(super) fn open_read(&self, path: &str, generation: &str) -> io::Result<Reader> {
        self.check(generation)?;
        if let Some(instance) = &self.instance {
            return instance.read(path);
        }
        let path = path_arg(path)?;
        if self.recursive {
            return relative::read(path);
        }
        let file = fs::OpenOptions::new()
            .read(true)
            .custom_flags(BACKUP)
            .open(path)?;
        let metadata = entry(path, &file)?;
        if metadata.kind != EntryKind::File {
            return Err(invalid("not a regular file"));
        }
        Ok(Reader {
            file,
            metadata,
            pins: vec![],
        })
    }
    pub(super) fn begin_write(
        &self,
        path: &str,
        generation: &str,
        mode: WriteMode,
    ) -> io::Result<Writer> {
        self.check(generation)?;
        if let Some(instance) = &self.instance {
            return instance.writer(path, mode).map(Writer::Relative);
        }
        let path = path_arg(path)?;
        if self.recursive {
            if mode != WriteMode::CreateNew {
                return Err(unsupported("recursive replacement is not supported"));
            }
            return relative::Stage::create(path).map(Writer::Relative);
        }
        Writer::new(path.to_path_buf(), mode)
    }
    pub(super) fn mkdir(&self, path: &str, generation: &str) -> io::Result<()> {
        self.check(generation)?;
        let _guard = PUBLISH
            .lock()
            .map_err(|_| io::Error::other("file publication lock poisoned"))?;
        if let Some(instance) = &self.instance {
            return instance.mkdir(path);
        }
        if self.recursive {
            return relative::mkdir(path_arg(path)?);
        }
        fs::create_dir(path_arg(path)?)
    }
    pub(super) fn instance_move(
        &self,
        from: &str,
        to: &str,
        generation: &str,
        source: &str,
        target: Option<&str>,
    ) -> io::Result<()> {
        self.check(generation)?;
        let _lock = PUBLISH
            .lock()
            .map_err(|_| io::Error::other("文件发布锁不可用"))?;
        self.instance
            .as_ref()
            .ok_or_else(|| invalid("缺少实例绑定"))?
            .rename(from, to, Some(source), target)
    }
    pub(super) fn identity_publish_available(&self, generation: &str) -> io::Result<bool> {
        self.check(generation)?;
        Ok(false)
    }
    pub(super) fn instance_proof(
        &self,
        path: &str,
        generation: &str,
    ) -> io::Result<crate::DirectoryProof> {
        self.check(generation)?;
        self.instance
            .as_ref()
            .ok_or_else(|| invalid("需要实例目录"))?
            .directory_proof(path)
    }
    pub(super) fn move_directory(
        &self,
        from: &str,
        to: &str,
        generation: &str,
        expected: &crate::DirectoryProof,
    ) -> io::Result<()> {
        self.check(generation)?;
        let _lock = PUBLISH
            .lock()
            .map_err(|_| io::Error::other("file publication lock poisoned"))?;
        self.instance
            .as_ref()
            .ok_or_else(|| invalid("需要实例目录"))?
            .rename_checked(from, to, Some(expected))
    }
    pub(super) fn rename(&self, from: &str, to: &str, generation: &str) -> io::Result<()> {
        self.check(generation)?;
        let _lock = PUBLISH
            .lock()
            .map_err(|_| io::Error::other("file publication lock poisoned"))?;
        if let Some(instance) = &self.instance {
            return instance.rename(from, to, None, None);
        }
        if self.recursive {
            return relative::rename(path_arg(from)?, path_arg(to)?);
        }
        move_new(path_arg(from)?, path_arg(to)?)
    }
    pub(super) fn delete(
        &self,
        path: &str,
        generation: &str,
        directory: bool,
        expected: Option<&str>,
    ) -> io::Result<()> {
        self.check(generation)?;
        let _guard = PUBLISH
            .lock()
            .map_err(|_| io::Error::other("file publication lock poisoned"))?;
        if let Some(instance) = &self.instance {
            return instance.delete(path, directory, expected);
        }
        let path = path_arg(path)?;
        if self.recursive || expected.is_some() {
            return relative::delete(path, directory, expected);
        }
        if directory {
            fs::remove_dir(path)
        } else {
            fs::remove_file(path)
        }
    }
    pub(super) fn begin_directory(&self, path: &str, generation: &str) -> io::Result<Directory> {
        self.check(generation)?;
        if let Some(instance) = &self.instance {
            return instance.directory(path).map(Directory);
        }
        relative::TreeStage::create(path_arg(path)?).map(Directory)
    }
    pub(super) fn begin_import(
        &self,
        path: &str,
        generation: &str,
        parent: &crate::DirectoryProof,
    ) -> io::Result<Directory> {
        self.check(generation)?;
        relative::TreeStage::import(path_arg(path)?, parent).map(Directory)
    }
    pub(super) fn clone_version(&self, generation: &str) -> io::Result<bool> {
        self.check(generation)?;
        Ok(true)
    }
}

fn path_arg(path: &str) -> io::Result<&Path> {
    use std::path::Prefix;
    if path.contains('\0') {
        return Err(invalid("invalid path"));
    }
    let p = Path::new(path);
    match p.components().next() {
        Some(Component::Prefix(x))
            if p.is_absolute()
                && matches!(
                    x.kind(),
                    Prefix::Disk(_)
                        | Prefix::UNC(..)
                        | Prefix::VerbatimDisk(_)
                        | Prefix::VerbatimUNC(..)
                ) =>
        {
            Ok(p)
        }
        _ => Err(invalid(
            "expected an absolute drive or UNC path, not a device path",
        )),
    }
}
fn parent(path: &Path) -> io::Result<&Path> {
    path.parent()
        .ok_or_else(|| invalid("root cannot be modified"))
}
fn inspect(path: &Path, nofollow: bool) -> io::Result<Entry> {
    let f = fs::OpenOptions::new()
        .access_mode(0x80)
        .custom_flags(BACKUP | if nofollow { NOFOLLOW } else { 0 })
        .open(path)?;
    entry(path, &f)
}
fn entry(path: &Path, file: &File) -> io::Result<Entry> {
    let metadata = file.metadata()?;
    let mut info = FileInfo {
        volume: 0,
        id: [0; 16],
    };
    if unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle(),
            18,
            &mut info,
            size_of::<FileInfo>() as u32,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    let file_id: String = info.id.iter().map(|b| format!("{b:02x}")).collect();
    let identity = format!("{}:{file_id}", info.volume);
    let kind = if metadata.file_attributes() & REPARSE != 0
        || unsafe { GetFileType(file.as_raw_handle()) } != 1
    {
        EntryKind::Other
    } else if metadata.is_dir() {
        EntryKind::Directory
    } else if metadata.is_file() {
        EntryKind::File
    } else {
        EntryKind::Other
    };
    let name = path
        .file_name()
        .map(|n| {
            n.to_str()
                .ok_or_else(|| invalid("entry name is not valid Unicode"))
        })
        .transpose()?
        .unwrap_or("")
        .to_string();
    let modified_ms =
        metadata
            .modified()
            .ok()
            .and_then(|v| match v.duration_since(std::time::UNIX_EPOCH) {
                Ok(d) => i64::try_from(d.as_millis()).ok(),
                Err(e) => i64::try_from(e.duration().as_millis()).ok().map(|n| -n),
            });
    let revision = format!(
        "{identity}:{}:{}",
        metadata.len(),
        metadata.last_write_time()
    );
    Ok(Entry {
        name,
        kind,
        size: metadata.len(),
        modified_ms,
        revision,
        identity,
    })
}

#[repr(C)]
struct FileInfo {
    volume: u64,
    id: [u8; 16],
}
#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetFileInformationByHandleEx(
        file: *mut std::ffi::c_void,
        class: i32,
        info: *mut FileInfo,
        size: u32,
    ) -> i32;
    fn GetFileType(file: *mut std::ffi::c_void) -> u32;
    fn MoveFileExW(source: *const u16, destination: *const u16, flags: u32) -> i32;
    fn ReplaceFileW(
        replaced: *const u16,
        replacement: *const u16,
        backup: *const u16,
        flags: u32,
        exclude: *mut std::ffi::c_void,
        reserved: *mut std::ffi::c_void,
    ) -> i32;
}
fn wide(path: &Path) -> Vec<u16> {
    path.as_os_str().encode_wide().chain([0]).collect()
}
fn move_new(source: &Path, dest: &Path) -> io::Result<()> {
    let source = wide(source);
    let dest = wide(dest);
    if unsafe { MoveFileExW(source.as_ptr(), dest.as_ptr(), 0) } == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

pub(super) struct Reader {
    file: File,
    metadata: Entry,
    pins: Vec<File>,
}
impl Reader {
    pub(super) fn metadata(&self) -> &Entry {
        &self.metadata
    }
}
impl Read for Reader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if !self.pins.is_empty() && !relative::unlinked(&self.file, EntryKind::File)? {
            return Err(denied("在途文件已出现硬链接"));
        }
        self.file.read(buf)
    }
}
impl Seek for Reader {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        self.file.seek(pos)
    }
}

pub(super) enum Writer {
    Path(PathWriter),
    Relative(relative::Stage),
}
impl Writer {
    fn new(target: PathBuf, mode: WriteMode) -> io::Result<Self> {
        PathWriter::new(target, mode).map(Self::Path)
    }
    pub(super) fn commit(self) -> io::Result<Entry> {
        match self {
            Self::Path(w) => w.commit(),
            Self::Relative(w) => w.commit(),
        }
    }
    pub(super) fn commit_before(self, unix_ms: u64) -> io::Result<Entry> {
        match self {
            Self::Relative(w) => w.commit_before(unix_ms),
            Self::Path(_) => Err(invalid("到期发布仅允许实例上传新文件")),
        }
    }
    pub(super) fn abort(self) -> io::Result<()> {
        match self {
            Self::Path(w) => w.abort(),
            Self::Relative(w) => w.abort(),
        }
    }
}
impl Write for Writer {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Self::Path(w) => w.write(buf),
            Self::Relative(w) => w.write(buf),
        }
    }
    fn flush(&mut self) -> io::Result<()> {
        match self {
            Self::Path(w) => w.flush(),
            Self::Relative(w) => w.flush(),
        }
    }
}
pub(super) struct PathWriter {
    file: NamedTempFile,
    target: PathBuf,
    mode: WriteMode,
}
impl PathWriter {
    fn new(target: PathBuf, mode: WriteMode) -> io::Result<Self> {
        if let WriteMode::IfRevision(ref expected) = mode {
            let current = inspect(&target, true).map_err(|e| {
                if e.kind() == io::ErrorKind::NotFound {
                    changed()
                } else {
                    e
                }
            })?;
            if current.kind != EntryKind::File || &current.revision != expected {
                return Err(changed());
            }
        }
        if matches!(mode, WriteMode::CreateNew) {
            match fs::symlink_metadata(&target) {
                Ok(_) => return Err(io::ErrorKind::AlreadyExists.into()),
                Err(e) if e.kind() == io::ErrorKind::NotFound => (),
                Err(e) => return Err(e),
            }
        }
        let file = tempfile::Builder::new()
            .prefix(".gsm-stage-")
            .tempfile_in(parent(&target)?)?;
        Ok(Self { file, target, mode })
    }
    pub(super) fn commit(mut self) -> io::Result<Entry> {
        self.file.as_file_mut().sync_all()?;
        let result = entry(&self.target, self.file.as_file())?;
        let (file, stage) = self.file.into_parts();
        drop(file);
        let _guard = PUBLISH
            .lock()
            .map_err(|_| io::Error::other("file publication lock poisoned"))?;
        if let WriteMode::IfRevision(ref expected) = self.mode {
            let actual = inspect(&self.target, true).map_err(|e| {
                if e.kind() == io::ErrorKind::NotFound {
                    changed()
                } else {
                    e
                }
            })?;
            if actual.kind != EntryKind::File || &actual.revision != expected {
                return Err(changed());
            }
        }
        match self.mode {
            WriteMode::CreateNew => move_new(&stage, &self.target)?,
            WriteMode::Replace | WriteMode::IfRevision(_) => match inspect(&self.target, true) {
                Err(e)
                    if e.kind() == io::ErrorKind::NotFound && self.mode == WriteMode::Replace =>
                {
                    move_new(&stage, &self.target)?
                }
                Err(e) => return Err(e),
                Ok(found) if found.kind == EntryKind::File => {
                    let dest = wide(&self.target);
                    let source = wide(&stage);
                    if unsafe {
                        ReplaceFileW(
                            dest.as_ptr(),
                            source.as_ptr(),
                            std::ptr::null(),
                            0,
                            std::ptr::null_mut(),
                            std::ptr::null_mut(),
                        )
                    } == 0
                    {
                        let e = io::Error::last_os_error();
                        if matches!(e.raw_os_error(), Some(1175..=1177)) {
                            return Err(io::Error::new(io::ErrorKind::ConnectionAborted, e));
                        }
                        return Err(e);
                    }
                }
                Ok(_) => return Err(invalid("replacement target is not a regular file")),
            },
        }
        Ok(result)
    }
    pub(super) fn abort(self) -> io::Result<()> {
        self.file.close()
    }
}
impl Write for PathWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.file.as_file_mut().write(buf)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.file.as_file_mut().flush()
    }
}

pub(super) struct Directory(relative::TreeStage);
impl Directory {
    pub(super) fn mkdir(&self, path: &str) -> io::Result<()> {
        self.0.mkdir(path)
    }
    pub(super) fn begin_write(&self, path: &str) -> io::Result<Writer> {
        self.0.writer(path).map(Writer::Relative)
    }
    pub(super) fn publish_child(&mut self, path: &str) -> io::Result<()> {
        self.0.publish_child(path)
    }
    pub(super) fn proof(&self) -> io::Result<crate::DirectoryProof> {
        self.0.proof()
    }
    pub(super) fn commit(self) -> io::Result<()> {
        self.0.commit()
    }
    pub(super) fn abort(self) -> io::Result<()> {
        self.0.abort()
    }
}
