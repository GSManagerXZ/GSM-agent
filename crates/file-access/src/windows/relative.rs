use super::*;
#[path = "bound_remove.rs"]
mod bound;
pub(super) use bound::{bind_directory, remove_bound_directory};
pub(crate) use bound::{clear_host_directory, host_directory_proof};
#[path = "instance.rs"]
mod instance;
pub(super) use instance::Instance;
pub(super) fn unlinked(file: &File, kind: EntryKind) -> io::Result<bool> {
    instance::unlinked(file, kind)
}
#[path = "clone.rs"]
mod clone;
use crate::clone::{MAX_CLONE_DEPTH, normalize_link};
pub(crate) use clone::CloneStage;
use std::{
    ffi::{OsStr, OsString, c_void},
    os::windows::io::FromRawHandle,
    sync::Mutex,
};

const DIRECTORY: u32 = 1;
const ATTR: u32 = 0x80;
const SYNC: u32 = 0x100000;
const DELETE: u32 = 0x10000;
const NO_REPARSE: u32 = 0x1000;
const DIRECTORY_ATTRIBUTE: u32 = 0x10;
/// FILE_WRITE_ATTRIBUTES：剥离只读属性所需的附加访问权。
const WRITE_ATTRIBUTES: u32 = 0x100;

#[repr(C)]
struct Unicode {
    len: u16,
    max: u16,
    data: *mut u16,
}
#[repr(C)]
struct Attributes {
    len: u32,
    root: *mut c_void,
    name: *mut Unicode,
    flags: u32,
    security: *mut c_void,
    qos: *mut c_void,
}
#[repr(C)]
struct Status {
    status: usize,
    bytes: usize,
}
#[link(name = "ntdll")]
unsafe extern "system" {
    fn NtCreateFile(
        out: *mut *mut c_void,
        access: u32,
        attributes: *const Attributes,
        status: *mut Status,
        allocation: *const i64,
        file_attributes: u32,
        sharing: u32,
        disposition: u32,
        options: u32,
        ea: *const c_void,
        ea_len: u32,
    ) -> i32;
    fn NtQueryDirectoryFile(
        dir: *mut c_void,
        event: *mut c_void,
        apc: *mut c_void,
        apc_ctx: *mut c_void,
        status: *mut Status,
        data: *mut c_void,
        len: u32,
        class: u32,
        single: u8,
        filter: *const Unicode,
        restart: u8,
    ) -> i32;
    fn NtSetInformationFile(
        file: *mut c_void,
        status: *mut Status,
        data: *const c_void,
        len: u32,
        class: u32,
    ) -> i32;
    fn RtlNtStatusToDosError(status: i32) -> u32;
}
#[link(name = "kernel32")]
unsafe extern "system" {
    fn SetFileInformationByHandle(
        file: *mut c_void,
        class: u32,
        data: *const c_void,
        len: u32,
    ) -> i32;
}
fn nt(code: i32) -> io::Result<()> {
    if code >= 0 {
        return Ok(());
    }
    if code as u32 == 0xc000050b {
        return Err(denied("recursive access does not follow reparse points"));
    }
    Err(io::Error::from_raw_os_error(
        unsafe { RtlNtStatusToDosError(code) } as i32,
    ))
}
fn ordinary(file: &File) -> io::Result<()> {
    if file.metadata()?.file_attributes() & REPARSE != 0 {
        return Err(denied("recursive access does not follow reparse points"));
    }
    Ok(())
}
fn child(
    parent: &File,
    name: &OsStr,
    access: u32,
    directory: bool,
    disposition: u32,
    allow_leaf_reparse: bool,
) -> io::Result<File> {
    child_shared(
        parent,
        name,
        access,
        directory,
        disposition,
        allow_leaf_reparse,
        7,
    )
}

fn child_shared(
    parent: &File,
    name: &OsStr,
    access: u32,
    directory: bool,
    disposition: u32,
    allow_leaf_reparse: bool,
    sharing: u32,
) -> io::Result<File> {
    let mut name: Vec<u16> = name.encode_wide().collect();
    if name.is_empty()
        || name.iter().any(|v| matches!(*v, 0 | 47 | 58 | 92))
        || name == [46]
        || name == [46, 46]
    {
        return Err(invalid("invalid recursive Windows path component"));
    }
    let len: u16 = (name.len() * 2)
        .try_into()
        .map_err(|_| invalid("Windows component too long"))?;
    let mut unicode = Unicode {
        len,
        max: len,
        data: name.as_mut_ptr(),
    };
    let attributes = Attributes {
        len: size_of::<Attributes>() as u32,
        root: parent.as_raw_handle(),
        name: &mut unicode,
        flags: 0x40 | if allow_leaf_reparse { 0 } else { NO_REPARSE },
        security: std::ptr::null_mut(),
        qos: std::ptr::null_mut(),
    };
    let mut status = Status {
        status: 0,
        bytes: 0,
    };
    let mut raw = std::ptr::null_mut();
    let opts = 0x20
        | if directory { DIRECTORY } else { 0 }
        | if allow_leaf_reparse { NOFOLLOW } else { 0 };
    nt(unsafe {
        NtCreateFile(
            &mut raw,
            access | ATTR | SYNC,
            &attributes,
            &mut status,
            std::ptr::null(),
            0x80,
            sharing,
            disposition,
            opts,
            std::ptr::null(),
            0,
        )
    })?;
    let file = unsafe { File::from_raw_handle(raw) };
    if !allow_leaf_reparse {
        ordinary(&file)?;
    }
    Ok(file)
}
fn split(path: &Path) -> io::Result<(File, Vec<OsString>)> {
    let mut components = path.components();
    let prefix = components.next().ok_or_else(|| invalid("missing volume"))?;
    if !matches!(components.next(), Some(Component::RootDir)) {
        return Err(invalid("missing absolute root"));
    }
    let mut root = PathBuf::from(prefix.as_os_str());
    root.push("\\");
    let file = fs::OpenOptions::new()
        .access_mode(0x21 | ATTR)
        .custom_flags(BACKUP | NOFOLLOW)
        .open(root)?;
    ordinary(&file)?;
    let parts = components
        .map(|part| match part {
            Component::Normal(n) => Ok(n.to_os_string()),
            _ => Err(invalid("non-normal recursive Windows component")),
        })
        .collect::<io::Result<_>>()?;
    Ok((file, parts))
}
fn descend(mut file: File, parts: &[OsString]) -> io::Result<File> {
    for part in parts {
        file = child(&file, part, 0x21, true, 1, false)?;
    }
    Ok(file)
}
/// B1：与 `descend` 相同的逐级打开，但每一级目录以共享模式 3
/// （`FILE_SHARE_READ | FILE_SHARE_WRITE`，不含 `FILE_SHARE_DELETE`，
/// 见 `instance::pin`）打开：仿照 `instance::pin` 返回含卷根与逐级
/// 祖先的完整路径链——若中途释放祖先句柄，在允许改名已打开子目录
/// 的文件系统上祖先仍可被换名，整条链存续期间任何进程都无法把这
/// 条路径的任何一级改名或删除，发布守卫用它把源与目标父目录固定
/// 到 `rename_handle` 返回。
fn descend_shared(file: File, parts: &[OsString]) -> io::Result<Vec<File>> {
    let mut pins = vec![file];
    for part in parts {
        let file = child_shared(pins.last().unwrap(), part, 0x21, true, 1, false, 3)?;
        pins.push(file);
    }
    Ok(pins)
}
fn target(path: &Path) -> io::Result<(File, OsString)> {
    let (root, mut parts) = split(path)?;
    let name = parts
        .pop()
        .ok_or_else(|| invalid("cannot mutate a volume root"))?;
    Ok((descend(root, &parts)?, name))
}
pub(super) fn stat(path: &Path) -> io::Result<Entry> {
    let (root, mut parts) = split(path)?;
    match parts.pop() {
        Some(name) => entry(
            path,
            &child(&descend(root, &parts)?, &name, 0, false, 1, true)?,
        ),
        None => entry(path, &root),
    }
}
pub(super) fn read(path: &Path) -> io::Result<Reader> {
    let (parent, name) = target(path)?;
    let file = child(&parent, &name, 1, false, 1, false)?;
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
pub(super) fn list(path: &Path, after: Option<&str>, limit: usize) -> io::Result<Vec<Entry>> {
    let (root, parts) = split(path)?;
    list_dir(&descend(root, &parts)?, after, limit)
}
fn list_dir(dir: &File, after: Option<&str>, limit: usize) -> io::Result<Vec<Entry>> {
    list_inner(dir, after, limit, false)
}
fn list_inner(
    dir: &File,
    after: Option<&str>,
    limit: usize,
    scoped: bool,
) -> io::Result<Vec<Entry>> {
    crate::list_page(
        after,
        limit,
        scoped,
        |_, visit| list_names(dir, scoped, visit),
        |name| {
            let file = match child(dir, OsStr::new(name), 0, false, 1, true) {
                Ok(file) => file,
                Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
                Err(e) => return Err(e),
            };
            let mut item = entry(Path::new(name), &file)?;
            if scoped {
                if !stage_component(name)
                    || item.kind == EntryKind::Other
                    || !instance::unlinked(&file, item.kind)?
                {
                    item.kind = EntryKind::Other;
                    item.identity.clear();
                    item.revision.clear();
                    item.size = 0;
                    item.modified_ms = None;
                } else {
                    instance::change_revision(&file, &mut item)?;
                }
            }
            Ok(Some(item))
        },
    )
}

fn list_names(
    dir: &File,
    scoped: bool,
    visit: &mut dyn FnMut(&str) -> io::Result<()>,
) -> io::Result<()> {
    names_chunk(dir, scoped, None, visit).map(drop)
}
fn names_chunk(
    dir: &File,
    scoped: bool,
    single_page: Option<bool>,
    visit: &mut dyn FnMut(&str) -> io::Result<()>,
) -> io::Result<bool> {
    let mut buffer = [0u64; 512];
    let mut restart = u8::from(single_page.unwrap_or(true));
    loop {
        let mut status = Status {
            status: 0,
            bytes: 0,
        };
        let rc = unsafe {
            NtQueryDirectoryFile(
                dir.as_raw_handle(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &mut status,
                buffer.as_mut_ptr().cast(),
                size_of_val(&buffer) as u32,
                12,
                u8::from(!scoped),
                std::ptr::null(),
                restart,
            )
        };
        restart = 0;
        if rc as u32 == 0x80000006 {
            break;
        }
        nt(rc)?;
        let bytes = unsafe {
            std::slice::from_raw_parts(buffer.as_ptr().cast::<u8>(), size_of_val(&buffer))
        };
        if !(12..=bytes.len()).contains(&status.bytes) {
            return Err(invalid("invalid directory record"));
        }
        // FileNamesInformation 一次可能返回多条，逐条校验系统给出的范围。
        let mut rest = &bytes[..status.bytes];
        loop {
            let next = u32::from_ne_bytes(rest[..4].try_into().unwrap()) as usize;
            let len = u32::from_ne_bytes(rest[8..12].try_into().unwrap()) as usize;
            if len == 0 || len % 2 != 0 || len > rest.len() - 12 {
                return Err(invalid(
                    "读取目录失败：系统返回的文件名长度无效，请刷新后重试",
                ));
            }
            if next != 0 && (next < 12 + len || next > rest.len() - 12) {
                return Err(invalid(
                    "读取目录失败：系统返回的下一条偏移无效，请刷新后重试",
                ));
            }
            let name = String::from_utf16(
                &rest[12..12 + len]
                    .chunks_exact(2)
                    .map(|v| u16::from_ne_bytes([v[0], v[1]]))
                    .collect::<Vec<_>>(),
            )
            .map_err(|_| invalid("directory entry is not valid Unicode"))?;
            if name != "." && name != ".." && !(scoped && instance::staging_name(&name)) {
                visit(&name)?;
            }
            if next == 0 {
                break;
            }
            rest = &rest[next..];
        }
        if single_page.is_some() {
            return Ok(true);
        }
    }
    Ok(false)
}
pub(super) fn mkdir(path: &Path) -> io::Result<()> {
    let (parent, name) = target(path)?;
    child(&parent, &name, 0, true, 2, false).map(drop)
}
pub(super) fn rename(from: &Path, to: &Path) -> io::Result<()> {
    let (old, source) = target(from)?;
    let (new, dest) = target(to)?;
    let file = child(&old, &source, DELETE, false, 1, false)?;
    rename_handle(&file, &new, &dest)
}
fn rename_handle(file: &File, parent: &File, name: &OsStr) -> io::Result<()> {
    #[repr(C)]
    struct Rename {
        flags: u32,
        root: *mut c_void,
        length: u32,
        name: [u16; 1],
    }
    let name: Vec<u16> = name.encode_wide().collect();
    let start = std::mem::offset_of!(Rename, name);
    let len = start + name.len() * 2;
    let mut data = vec![
        0usize;
        len.div_ceil(size_of::<usize>())
            .max(size_of::<Rename>().div_ceil(size_of::<usize>()))
    ];
    let raw = data.as_mut_ptr().cast::<Rename>();
    // 按系统结构对齐，并在可变长字段中复制名称。
    unsafe {
        (*raw).root = parent.as_raw_handle();
        (*raw).length = (name.len() * 2) as u32;
        std::ptr::copy_nonoverlapping(
            name.as_ptr(),
            data.as_mut_ptr().cast::<u8>().add(start).cast::<u16>(),
            name.len(),
        );
        let mut status = Status {
            status: 0,
            bytes: 0,
        };
        nt(NtSetInformationFile(
            file.as_raw_handle(),
            &mut status,
            data.as_ptr().cast(),
            len.max(size_of::<Rename>()) as u32,
            10,
        ))
    }
}

fn retry_staged_open<T>(
    mut operation: impl FnMut() -> io::Result<T>,
    mut wait: impl FnMut(std::time::Duration),
) -> io::Result<T> {
    for attempt in 0..=13 {
        match operation() {
            Err(error) if error.raw_os_error() == Some(32) && attempt < 13 => {
                wait(std::time::Duration::from_millis(
                    (25u64 << attempt).min(5_000),
                ));
            }
            result => return result,
        }
    }
    unreachable!("最后一次打开必定返回结果")
}

#[cfg(test)]
mod staged_open_tests {
    use super::{TreeStage, retry_staged_open};
    use std::{cell::Cell, io, time::Duration};

    #[test]
    fn merging_waits_only_for_the_staged_reader() -> io::Result<()> {
        use std::{fs, io::Write, os::windows::fs::OpenOptionsExt, thread};
        let temp = tempfile::tempdir()?;
        let target = temp.path().join("target");
        fs::create_dir(&target)?;
        let mut stage = TreeStage::create(&target)?;
        let mut writer = stage.writer("child")?;
        writer.write_all(b"original")?;
        writer.commit()?;
        let path = crate::windows::binding::final_path(&stage.tree.dir)?;
        let reader = fs::OpenOptions::new()
            .read(true)
            .share_mode(1)
            .open(std::path::Path::new(&path).join("child"))?;
        assert_eq!(
            stage.tree.owned("child").unwrap_err().raw_os_error(),
            Some(32)
        );
        thread::scope(|s| {
            s.spawn(move || {
                thread::sleep(Duration::from_millis(100));
                drop(reader);
            });
            stage.publish_child("child")
        })?;
        stage.abort()?;
        assert_eq!(fs::read(target.join("child"))?, b"original");
        assert_eq!(fs::read_dir(temp.path())?.count(), 1);
        Ok(())
    }

    #[test]
    fn retries_only_transient_windows_sharing_violations() {
        let attempts = Cell::new(0);
        let waited = Cell::new(Duration::ZERO);
        let result = retry_staged_open(
            || {
                let attempt = attempts.get();
                attempts.set(attempt + 1);
                if attempt < 10 {
                    Err(io::Error::from_raw_os_error(32))
                } else {
                    Ok(())
                }
            },
            |delay| waited.set(waited.get() + delay),
        );
        assert!(result.is_ok());
        assert_eq!(attempts.get(), 11);
        assert!(waited.get() > Duration::from_millis(6_375));

        let attempts = Cell::new(0);
        let result: io::Result<()> = retry_staged_open(
            || {
                attempts.set(attempts.get() + 1);
                Err(io::Error::from_raw_os_error(5))
            },
            |_| {},
        );
        assert_eq!(result.unwrap_err().raw_os_error(), Some(5));
        assert_eq!(attempts.get(), 1);

        let attempts = Cell::new(0);
        let waited = Cell::new(Duration::ZERO);
        let result: io::Result<()> = retry_staged_open(
            || {
                attempts.set(attempts.get() + 1);
                Err(io::Error::from_raw_os_error(32))
            },
            |delay| waited.set(waited.get() + delay),
        );
        assert_eq!(result.unwrap_err().raw_os_error(), Some(32));
        assert_eq!(attempts.get(), 14);
        assert_eq!(waited.get(), Duration::from_millis(31_375));
    }
}

/// B1：子树内不再持有任何句柄时的真实换父——`PublishGuard::pin` 每次
/// 发布前按共享模式 3 逐级重开目标父路径并比对开始时固定的卷号+文件
/// ID 身份，原址重建的新目录身份必然不符，必须返回 `changed` 拒绝发布；
/// 换父前的同路径复核则必须放行。集成测试拿不到 `pub(crate)` 的
/// `PublishGuard`，且集成测试内暂存句柄导致换父在 NTFS 层就报 error 5
/// （见 tests/windows.rs 的 `clone_commit_refuses_swapped_target_parent`），
/// 因此直接构造守卫在本模块验证。
#[cfg(test)]
mod publish_guard_tests {
    use super::{PublishGuard, descend, entry, split};
    use std::{fs, io, path::Path};

    #[test]
    fn pin_refuses_swapped_target_parent_identity() -> io::Result<()> {
        let temp = tempfile::tempdir()?;
        let source = temp.path().join("game");
        let parent = temp.path().join("outer");
        fs::create_dir(&source)?;
        fs::create_dir(&parent)?;
        let (root, parts) = split(&source)?;
        let proof = crate::windows::binding::proof(&descend(root, &parts)?)?;
        let (root, parts) = split(&parent)?;
        let parent_file = descend(root, &parts)?;
        let guard = PublishGuard {
            source_path: source.clone(),
            source_proof: proof,
            parent_path: parent.clone(),
            parent_identity: entry(Path::new(""), &parent_file)?.identity,
        };
        guard.pin().expect("换父前复核必须放行");
        // 关闭自己持有的父句柄后换父：改名走并在原址重建空新目录，
        // MFT 记录不复用，重开比对的卷号+文件 ID 必然不符。
        drop(parent_file);
        fs::rename(&parent, temp.path().join("outer-moved"))?;
        fs::create_dir(&parent)?;
        let error = guard.pin().err().expect("换父后必须拒绝发布");
        assert_eq!(error.kind(), io::ErrorKind::InvalidData, "{error}");
        Ok(())
    }
}
fn replace_handle(
    file: &File,
    parent: &File,
    name: &OsStr,
    revision: &str,
    preserve: bool,
    before: Option<u64>,
) -> io::Result<(File, OsString)> {
    let original = child_shared(
        parent,
        name,
        DELETE | if preserve { 0x20000 | 1 } else { 0 },
        false,
        1,
        false,
        1,
    )?;
    instance::canonical(&original, name)?;
    let current = instance::regular(&original, name)?;
    if current.kind != EntryKind::File || current.revision != revision {
        return Err(changed());
    }
    if preserve {
        instance::preserve(&original, file)?;
    }
    // NTFS 不允许原文件禁止共享删除时直接覆盖。先用同一独占句柄隔离原件，
    // 再不可覆盖发布；第三方抢占原名时保留隔离原件，不覆盖第三方文件。
    let backup = OsString::from(format!(".gsm-stage-{}", uuid::Uuid::new_v4().simple()));
    if let Some(unix_ms) = before {
        crate::check_publish_time(unix_ms)?;
    }
    rename_handle(&original, parent, &backup)?;
    if let Err(error) = before
        .map(crate::check_publish_time)
        .transpose()
        .and_then(|_| rename_handle(file, parent, name))
    {
        return match rename_handle(&original, parent, name) {
            Ok(()) => Err(error),
            Err(restore) => Err(io::Error::new(
                io::ErrorKind::ConnectionAborted,
                format!("条件发布后无法恢复原位，保留原件 {backup:?}：{error}；{restore}"),
            )),
        };
    }
    Ok((original, backup))
}
fn discard_backup((original, backup): (File, OsString)) -> io::Result<()> {
    disposition(&original).map_err(|e| {
        io::Error::new(
            io::ErrorKind::ConnectionAborted,
            format!("新内容已发布，原件 {backup:?} 未清理：{e}"),
        )
    })
}
fn disposition(file: &File) -> io::Result<()> {
    let yes: u8 = 1;
    if unsafe { SetFileInformationByHandle(file.as_raw_handle(), 4, (&yes as *const u8).cast(), 1) }
        == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// B7：剥离 FILE_ATTRIBUTE_READONLY（置为 FILE_ATTRIBUTE_NORMAL）。
/// 只读文件与目录直接设置删除位会被系统拒绝，清理前必须先剥离。
fn clear_readonly(file: &File) -> io::Result<()> {
    #[repr(C)]
    struct Basic {
        creation: i64,
        access: i64,
        write: i64,
        change: i64,
        attributes: u32,
    }
    let info = Basic {
        creation: 0,
        access: 0,
        write: 0,
        change: 0,
        attributes: 0x80,
    };
    if unsafe {
        SetFileInformationByHandle(
            file.as_raw_handle(),
            0,
            (&info as *const Basic).cast(),
            size_of::<Basic>() as u32,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// 只读暂存项以 FILE_WRITE_ATTRIBUTES 附加权限重开并核对身份未被替换。
/// 删除句柄只有 DELETE 访问权，直接设置 FileBasicInformation 会被系统
/// 拒绝，只读暂存项因此残留且取消升级为结果未知。重开句柄只申请属性
/// 写入，不申请 DELETE，与仍持有的删除句柄互不冲突；绝不跟随重解析点。
fn reopen_writable(parent: &File, name: &OsStr, expected: &str) -> io::Result<File> {
    let file = child_shared(parent, name, WRITE_ATTRIBUTES, false, 1, false, 7)?;
    if entry(Path::new(""), &file)?.identity != expected {
        return Err(changed());
    }
    Ok(file)
}

/// B3：剥离只读属性前核查重开句柄的链接数。只读属性属于文件本体而非
/// 单个目录项：暂存残项若还是同卷目录外外部原件的硬链接（或已记录项
/// 在暂存期间被外部追加硬链接），剥离会同时篡改暂存树之外的文件。多
/// 链接时保留只读属性并明确返回清理失败，绝不静默波及外部原件。
fn clear_readonly_unlinked(writable: &File, kind: EntryKind, path: &str) -> io::Result<()> {
    if !unlinked(writable, kind)? {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "暂存项 {path} 是多硬链接文件，剥离只读属性会波及暂存树之外的原件，已保留只读并中止清理"
            ),
        ));
    }
    clear_readonly(writable)
}

pub(crate) struct Stage {
    file: File,
    parent: File,
    name: OsString,
    live: bool,
    owner: Option<(Arc<Tree>, String)>,
    pins: Vec<File>,
    revision: Option<String>,
}
impl Stage {
    pub(super) fn create(path: &Path) -> io::Result<Self> {
        let (parent, name) = target(path)?;
        Self::new(parent, name)
    }
    fn new(parent: File, name: OsString) -> io::Result<Self> {
        Self::new_inner(parent, name, vec![], None, false)
    }
    fn new_inner(
        parent: File,
        name: OsString,
        pins: Vec<File>,
        revision: Option<String>,
        scoped: bool,
    ) -> io::Result<Self> {
        let temp = OsString::from(format!(".gsm-stage-{}", uuid::Uuid::new_v4().simple()));
        let file = child_shared(
            &parent,
            &temp,
            DELETE | 2 | if revision.is_some() { 0x00060000 } else { 0 },
            false,
            2,
            false,
            if scoped { 0 } else { 7 },
        )?;
        Ok(Self {
            file,
            parent,
            name,
            live: true,
            owner: None,
            pins,
            revision,
        })
    }
    pub(super) fn commit(self) -> io::Result<Entry> {
        self.publish(None)
    }
    pub(super) fn commit_before(self, unix_ms: u64) -> io::Result<Entry> {
        if self.pins.is_empty() {
            return Err(invalid("到期发布仅允许实例上传新文件或按版本替换"));
        }
        self.publish(Some(unix_ms))
    }
    fn publish(mut self, before: Option<u64>) -> io::Result<Entry> {
        self.file.sync_all()?;
        if let Some((tree, path)) = &self.owner {
            let entry = entry(Path::new(&self.name), &self.file)?;
            tree.remember(path, entry.identity.clone(), None);
            self.live = false;
            return Ok(entry);
        }
        let _guard = PUBLISH
            .lock()
            .map_err(|_| io::Error::other("file publication lock poisoned"))?;
        for dir in &self.pins {
            ordinary(dir)?;
        }
        if let Some(revision) = &self.revision {
            let backup =
                replace_handle(&self.file, &self.parent, &self.name, revision, true, before)?;
            self.live = false;
            discard_backup(backup)?;
        } else {
            if let Some(unix_ms) = before {
                crate::check_publish_time(unix_ms)?;
            }
            rename_handle(&self.file, &self.parent, &self.name)?;
        }
        self.live = false;
        if self.pins.is_empty() {
            entry(Path::new(&self.name), &self.file)
        } else {
            instance::regular(&self.file, &self.name)
        }
        .map_err(|e| io::Error::new(io::ErrorKind::ConnectionAborted, e))
    }
    pub(super) fn abort(mut self) -> io::Result<()> {
        disposition(&self.file)?;
        self.live = false;
        Ok(())
    }
}
impl Drop for Stage {
    fn drop(&mut self) {
        if self.live {
            let _ = disposition(&self.file);
        }
    }
}
impl Write for Stage {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.file.write(buf)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}

struct Tree {
    dir: File,
    /// 已记录的暂存子项：路径 → (身份, 链接类型)。`Some(is_dir)` 表示
    /// 符号链接及其目录属性；`None` 表示普通文件或目录。
    children: Mutex<Vec<(String, String, Option<bool>)>>,
    scoped: bool,
    /// B6：克隆暂存树发布前同样整树复核条目与已记录符号链接身份。
    verify_publish: bool,
}
pub(crate) struct TreeStage {
    tree: Arc<Tree>,
    parent: Option<(File, OsString)>,
    merge: Option<File>,
    live: bool,
    pins: Vec<File>,
    /// 克隆发布守卫：保存源路径/证明与目标父路径/身份，每次改名发布前
    /// 重开比对；换源或换父后拒绝把旧树发布出去。
    guard: Option<PublishGuard>,
}

/// 克隆发布的源/目标父复核与固定数据。源句柄允许共享删除：进入提交
/// 阶段后源目录可被改名并在原址重建，目标父目录也可能在重试间被换。
/// 每次 `rename_handle` 前按共享模式 3 逐级重开两条路径并比对开始时
/// 固定的证明/身份，不符按身份变化拒绝发布；比对通过后的两条完整
/// 路径链（含卷根与逐级祖先）一直保持到 `rename_handle` 返回，期间
/// 任何进程都无法把这两条路径的任何一级改名换身，复核与发布之间
/// 不再有窗口。每次重试都必须重新获取并重新比对（句柄随本次发布
/// 结束而释放）。
pub(crate) struct PublishGuard {
    source_path: PathBuf,
    source_proof: crate::DirectoryProof,
    parent_path: PathBuf,
    parent_identity: String,
}
/// B1：一次发布固定住的源与目标父完整路径链；保持到 `rename_handle`
/// 返回。
struct PinnedPublishPaths {
    /// 源路径链（卷根与逐级祖先）：仅用于固定源身份，防止复核后源
    /// 路径任何一级被改名换身。
    _source: Vec<File>,
    /// 目标父路径链：固定目标父整条路径身份，发布改名在其存续期内执行。
    _parent: Vec<File>,
}
impl PublishGuard {
    fn pin(&self) -> io::Result<PinnedPublishPaths> {
        // 源路径已不存在同样说明源目录被移走，与 Linux 执行器一致按
        // 身份变化拒绝发布。
        let (root, parts) = split(&self.source_path)?;
        let source = match descend_shared(root, &parts) {
            Ok(chain) => chain,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Err(changed()),
            Err(e) => return Err(e),
        };
        if crate::windows::binding::proof(source.last().unwrap())? != self.source_proof {
            return Err(changed());
        }
        let (root, parts) = split(&self.parent_path)?;
        let parent = match descend_shared(root, &parts) {
            Ok(chain) => chain,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Err(changed()),
            Err(e) => return Err(e),
        };
        if entry(Path::new(""), parent.last().unwrap())?.identity != self.parent_identity {
            return Err(changed());
        }
        Ok(PinnedPublishPaths {
            _source: source,
            _parent: parent,
        })
    }
}
impl TreeStage {
    pub(super) fn import(path: &Path, proof: &crate::DirectoryProof) -> io::Result<Self> {
        let (root, mut parts) = split(path)?;
        let name = parts.pop().ok_or_else(|| invalid("不能导入到卷根目录"))?;
        // 整条父路径固定到发布结束，不允许在暂存期间换名或换身。
        let pins = descend_shared(root, &parts)?;
        let parent = pins.last().unwrap();
        if crate::windows::binding::proof(parent)? != *proof {
            return Err(changed());
        }
        match child(parent, &name, 0, false, 1, true) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => (),
            Err(e) => return Err(e),
            Ok(_) => return Err(io::ErrorKind::AlreadyExists.into()),
        }
        Self::new(Some((parent.try_clone()?, name)), None, pins, true)
    }
    pub(super) fn create(path: &Path) -> io::Result<Self> {
        let (root, parts) = split(path)?;
        let (parent, merge) = if let Some((name, dirs)) = parts.split_last() {
            let parent = descend(root, dirs)?;
            let merge = match child(&parent, name, 0x21, true, 1, false) {
                Ok(f) => Some(f),
                Err(e) if e.kind() == io::ErrorKind::NotFound => None,
                Err(e) => return Err(e),
            };
            (Some((parent, name.clone())), merge)
        } else {
            (None, Some(root))
        };
        Self::new(parent, merge, vec![], false)
    }
    fn new(
        parent: Option<(File, OsString)>,
        merge: Option<File>,
        pins: Vec<File>,
        verify_publish: bool,
    ) -> io::Result<Self> {
        let base = parent.as_ref().map(|p| &p.0).or(merge.as_ref()).unwrap();
        let temp = OsString::from(format!(".gsm-stage-{}", uuid::Uuid::new_v4().simple()));
        let scoped = !pins.is_empty();
        let dir = child_shared(
            base,
            &temp,
            DELETE | 0x21,
            true,
            2,
            false,
            if scoped { 3 } else { 7 },
        )?;
        Ok(Self {
            tree: Arc::new(Tree {
                dir,
                children: Mutex::new(vec![]),
                scoped,
                verify_publish,
            }),
            parent,
            merge,
            live: true,
            pins,
            guard: None,
        })
    }
    /// 克隆发布用：在已校验并固定的父目录句柄内直接创建暂存目录（B7），
    /// 避免按路径二次解析产生 TOCTOU。B6：克隆暂存树独立启用条目与
    /// 已记录符号链接身份复核，整树未经 verify 一律拒绝发布。
    pub(crate) fn create_at(parent: File, name: OsString) -> io::Result<Self> {
        let merge = match child(&parent, &name, 0x21, true, 1, false) {
            Ok(f) => Some(f),
            Err(e) if e.kind() == io::ErrorKind::NotFound => None,
            Err(e) => return Err(e),
        };
        Self::new(Some((parent, name)), merge, vec![], true)
    }
    /// 克隆发布用：保存发布守卫，`verify_and_rename` 在每次改名前重开
    /// 比对源与目标父的身份，换源或换父后拒绝发布。
    pub(crate) fn set_publish_guard(&mut self, guard: PublishGuard) {
        self.guard = Some(guard);
    }
    pub(super) fn proof(&self) -> io::Result<crate::DirectoryProof> {
        crate::windows::binding::proof(&self.tree.dir)
    }
    pub(super) fn mkdir(&self, rel: &str) -> io::Result<()> {
        let (parent, name) = self.tree.target(rel)?;
        let file = child(&parent, &name, DELETE, true, 2, false)?;
        self.tree
            .remember(rel, entry(Path::new(""), &file)?.identity, None);
        Ok(())
    }
    pub(super) fn writer(&self, rel: &str) -> io::Result<Stage> {
        let (parent, name) = self.tree.target(rel)?;
        // 整棵树尚未发布，直接以 FILE_CREATE 独占新子项，不在持有删除句柄的树根内二次改名。
        let file = child_shared(&parent, &name, DELETE | 2, false, 2, false, 0)?;
        Ok(Stage {
            file,
            parent,
            name,
            live: true,
            owner: Some((self.tree.clone(), rel.into())),
            pins: vec![],
            revision: None,
        })
    }
    pub(super) fn publish_child(&mut self, rel: &str) -> io::Result<()> {
        self.idle()?;
        if relative_components(rel)?.len() != 1 {
            return Err(invalid("expected top-level staged child"));
        }
        let merge = self
            .merge
            .as_ref()
            .ok_or_else(|| invalid("merge target does not exist"))?;
        // 只重试打开私有子项；等待时释放发布锁，成功后持锁核对身份和目标再改名一次。
        let (_lock, file) = retry_staged_open(
            || {
                let lock = PUBLISH
                    .lock()
                    .map_err(|_| io::Error::other("file publication lock poisoned"))?;
                Ok((lock, self.tree.owned(rel)?))
            },
            std::thread::sleep,
        )?;
        if let Some((p, n)) = &self.parent {
            let current = child(p, n, 0, true, 1, false)?;
            if entry(Path::new(""), &current)?.identity != entry(Path::new(""), merge)?.identity {
                return Err(changed());
            }
        }
        if self.tree.scoped {
            self.pins.iter().try_for_each(ordinary)?;
            ordinary(merge)?;
            self.tree.verify(&file, Some(rel))?;
        }
        rename_handle(&file, merge, OsStr::new(rel))?;
        self.tree.children.lock().unwrap().retain(|(p, _, _)| {
            p != rel && !p.strip_prefix(rel).is_some_and(|s| s.starts_with('/'))
        });
        Ok(())
    }
    fn idle(&self) -> io::Result<()> {
        if Arc::strong_count(&self.tree) > 1 {
            Err(invalid("active staged writer"))
        } else {
            Ok(())
        }
    }
    pub(super) fn commit(mut self) -> io::Result<()> {
        self.idle()?;
        if let Err(error) = self.verify_and_rename() {
            if self.tree.verify_publish {
                self.abort().map_err(|cleanup| {
                    io::Error::new(
                        io::ErrorKind::ConnectionAborted,
                        format!("发布失败：{error}；无法确认克隆暂存已清理：{cleanup}"),
                    )
                })?;
            }
            return Err(error);
        }
        self.live = false;
        Ok(())
    }
    /// 克隆发布：对私有暂存目录改名，并对瞬态 `os error 32` 共享冲突退避重试。
    /// B7：借用式提交——发布失败（如 `AlreadyExists`）时保留暂存对象，
    /// 由调用方显式 `abort()` 清理，不再依赖吞错的 `Drop`。
    pub(crate) fn commit_with_retry(&mut self) -> io::Result<()> {
        self.idle()?;
        let mut attempt = 0;
        loop {
            match self.verify_and_rename() {
                Ok(()) => {
                    self.live = false;
                    return Ok(());
                }
                Err(error) if error.raw_os_error() == Some(32) && attempt < 13 => {
                    attempt += 1;
                    std::thread::sleep(std::time::Duration::from_millis(
                        (25u64 << attempt).min(5_000),
                    ));
                }
                Err(error) => return Err(error),
            }
        }
    }
    fn verify_and_rename(&mut self) -> io::Result<()> {
        let _lock = PUBLISH
            .lock()
            .map_err(|_| io::Error::other("file publication lock poisoned"))?;
        let (parent, name) = self
            .parent
            .as_ref()
            .ok_or_else(|| invalid("cannot replace volume root"))?;
        if self.tree.scoped || self.tree.verify_publish {
            self.pins.iter().try_for_each(ordinary)?;
            // B6：发布前整树复核——每个条目与重解析点 ID 必须与创建时
            // 记录的集合严格一致，多余或被替换条目一律拒绝发布。
            self.tree.verify(&self.tree.dir, None)?;
        }
        // B1：每次改名发布前按共享模式 3 逐级重开源与目标父路径并比对
        // 证明/身份，两条完整路径链（含逐级祖先）保持到 `rename_handle`
        // 返回；期间源与目标父整条路径都无法被改名换身，复核与发布
        // 之间不再有窗口。每次重试重新获取，重试间隔内发生的一切换身
        // 都会被新一次比对拒绝。
        let pinned = match &self.guard {
            Some(guard) => Some(guard.pin()?),
            None => None,
        };
        let result = rename_handle(&self.tree.dir, parent, name);
        // 两条固定句柄随本次发布结束而释放；下次重试重新获取并比对。
        drop(pinned);
        result
    }
    /// 克隆暂存树内的相对符号链接；记录身份以支持失败清理。
    pub(crate) fn symlink(&self, rel: &str, link: &str, directory: bool) -> io::Result<()> {
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn CreateSymbolicLinkW(symlink: *const u16, target: *const u16, flags: u32) -> u8;
        }
        // 执行器写入前的平台词法边界校验（B4）：Windows 按 `/`、`\` 分段并拒绝盘符。
        let parent_rel = rel.rsplit_once('/').map_or("", |(parent, _)| parent);
        normalize_link(parent_rel, link, true).map_err(|error| {
            io::Error::new(
                error.kind(),
                format!("暂存符号链接 {rel}（目标 {link:?}）越界：{error}"),
            )
        })?;
        let (parent, name) = self.tree.target(rel)?;
        let root = crate::windows::binding::final_path(&self.tree.dir)?;
        let staged = Path::new(&root).join(rel.replace('/', "\\"));
        let flags = u32::from(directory);
        if unsafe {
            CreateSymbolicLinkW(
                wide(&staged).as_ptr(),
                OsStr::new(link)
                    .encode_wide()
                    .chain([0])
                    .collect::<Vec<_>>()
                    .as_ptr(),
                flags,
            )
        } == 0
        {
            let error = io::Error::last_os_error();
            if error.raw_os_error() == Some(1314) {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!("系统缺少 SeCreateSymbolicLinkPrivilege，无法重建符号链接：{rel}"),
                ));
            }
            return Err(error);
        }
        let file = child(&parent, &name, 0, false, 1, true)?;
        let identity = entry(Path::new(name.as_os_str()), &file)?.identity;
        self.tree.remember(rel, identity, Some(directory));
        Ok(())
    }
    pub(super) fn abort(mut self) -> io::Result<()> {
        self.idle()?;
        self.tree.clean()?;
        self.live = false;
        Ok(())
    }
}
impl Drop for TreeStage {
    fn drop(&mut self) {
        if self.live && Arc::strong_count(&self.tree) == 1 {
            let _ = self.tree.clean();
        }
    }
}
fn stage_component(part: &str) -> bool {
    if part.contains(['\\', ':', '*', '?', '"', '<', '>', '|'])
        || part.ends_with([' ', '.'])
        || part.chars().any(|c| c < ' ')
    {
        return false;
    }
    let stem = part
        .split('.')
        .next()
        .unwrap()
        .trim_end_matches(' ')
        .to_ascii_uppercase();
    !matches!(
        stem.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) && !["COM", "LPT"].iter().any(|p| {
        stem.strip_prefix(p).is_some_and(|v| {
            matches!(
                v,
                "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
            )
        })
    })
}
impl Tree {
    fn target(&self, path: &str) -> io::Result<(File, OsString)> {
        let mut parts = relative_components(path)?;
        if parts
            .iter()
            .any(|part| !stage_component(part) || (self.scoped && instance::staging_name(part)))
        {
            return Err(invalid("invalid staged Windows name"));
        }
        let name = parts.pop().unwrap();
        let parts: Vec<_> = parts.into_iter().map(OsString::from).collect();
        Ok((descend(self.dir.try_clone()?, &parts)?, name.into()))
    }
    fn remember(&self, path: &str, identity: String, link: Option<bool>) {
        self.children
            .lock()
            .unwrap()
            .push((path.into(), identity, link));
    }
    /// 打开已记录身份的暂存子项。符号链接用 FILE_FLAG_OPEN_REPARSE_POINT
    /// 打开（目录链接另带 FILE_DIRECTORY_FILE），只拿到链接本身的句柄，
    /// 绝不进入其目标；比对文件 ID 后才允许删除（B5）。
    fn owned(&self, path: &str) -> io::Result<File> {
        let found = self
            .children
            .lock()
            .unwrap()
            .iter()
            .find(|(p, _, _)| p == path)
            .map(|(_, id, link)| (id.clone(), *link))
            .ok_or_else(changed)?;
        let (id, link) = found;
        let (parent, name) = self.target(path)?;
        let file = match link {
            Some(is_dir) => child_shared(&parent, &name, DELETE, is_dir, 1, true, 3)?,
            None => child_shared(
                &parent,
                &name,
                DELETE | if self.scoped { 1 } else { 0 },
                false,
                1,
                false,
                if self.scoped { 3 } else { 7 },
            )?,
        };
        if entry(Path::new(""), &file)?.identity != id {
            return Err(changed());
        }
        Ok(file)
    }
    fn verify(&self, start: &File, top: Option<&str>) -> io::Result<()> {
        use std::collections::BTreeMap;
        fn visit(
            dir: &File,
            prefix: &str,
            ids: &mut BTreeMap<&str, (&str, Option<bool>)>,
            scoped: bool,
            depth: u8,
        ) -> io::Result<()> {
            // B6：与克隆扫描一致的深度护栏；实例与克隆暂存树共用上限。
            if depth as usize > MAX_CLONE_DEPTH {
                return Err(invalid("暂存目录嵌套过深"));
            }
            let mut after = None;
            loop {
                let page = list_dir(dir, after.as_deref(), 128)?;
                if page.is_empty() {
                    return Ok(());
                }
                after = page.last().map(|e| e.name.clone());
                for item in page {
                    let name = OsStr::new(&item.name);
                    // 克隆源树可能合法包含 `.gsm-stage-<hex>` 样式的名字；
                    // 内部暂存名检查只适用于实例作用域，克隆树依靠下方
                    // 与记录集合严格一致的条目复核拦截外来条目（B6）。
                    if !stage_component(&item.name)
                        || (scoped && instance::staging_name(&item.name))
                    {
                        return Err(changed());
                    }
                    let path = if prefix.is_empty() {
                        item.name.clone()
                    } else {
                        format!("{prefix}/{}", item.name)
                    };
                    let Some((identity, link)) = ids.remove(path.as_str()) else {
                        return Err(changed());
                    };
                    let is_dir = item.kind == EntryKind::Directory;
                    if let Some(link_dir) = link {
                        // 已记录的符号链接：只核对链接自身身份，不跟随目标。
                        let file = child_shared(dir, name, 0, link_dir, 1, true, 3)?;
                        if entry(Path::new(""), &file)?.identity != identity {
                            return Err(changed());
                        }
                        continue;
                    }
                    let file = child_shared(
                        dir,
                        name,
                        if is_dir { 0x21 } else { 0 },
                        is_dir,
                        1,
                        false,
                        3,
                    )?;
                    let current = instance::regular(&file, name)?;
                    if current.kind != item.kind || current.identity.as_str() != identity {
                        return Err(changed());
                    }
                    if is_dir {
                        visit(&file, &path, ids, scoped, depth + 1)?;
                    }
                }
            }
        }
        let known = self.children.lock().unwrap();
        let mut ids: BTreeMap<_, _> = known
            .iter()
            .filter(|(path, _, _)| {
                top.is_none_or(|prefix: &str| {
                    path == prefix
                        || path
                            .strip_prefix(prefix)
                            .is_some_and(|tail| tail.starts_with('/'))
                })
            })
            .map(|(path, id, link)| (path.as_str(), (id.as_str(), *link)))
            .collect();
        let name = top.unwrap_or_default();
        let entry = instance::regular(start, OsStr::new(name))?;
        if top.is_some() && ids.remove(name) != Some((entry.identity.as_str(), None)) {
            return Err(changed());
        }
        if entry.kind == EntryKind::Directory {
            visit(start, name, &mut ids, self.scoped, 0)?;
        }
        if !ids.is_empty() {
            return Err(changed());
        }
        Ok(())
    }
    fn clean(&self) -> io::Result<()> {
        let paths: Vec<_> = self
            .children
            .lock()
            .unwrap()
            .iter()
            .rev()
            .map(|(p, _, _)| p.clone())
            .collect();
        for path in paths {
            match self.owned(&path) {
                Ok(f) => {
                    // B7：复制源文件的只读属性会原样带进暂存树；直接设置
                    // 删除位会被拒绝，删除前先剥离只读属性。清理失败如实
                    // 向上传播，绝不静默吞掉。
                    let attributes = f.metadata()?.file_attributes();
                    let reparse = attributes & REPARSE != 0;
                    let directory = !reparse && attributes & DIRECTORY_ATTRIBUTE != 0;
                    if attributes & 0x1 != 0 && !reparse {
                        // 删除句柄只有 DELETE 访问权，剥离只读必须以
                        // FILE_WRITE_ATTRIBUTES 附加权限重开并复核身份。
                        let current = entry(Path::new(""), &f)?;
                        let (parent, name) = self.target(&path)?;
                        let writable = reopen_writable(&parent, &name, &current.identity)?;
                        // B3：多链接残项可能是目录外的外部原件，剥离会
                        // 篡改外部只读属性；保留只读并明确报清理失败。
                        clear_readonly_unlinked(&writable, current.kind, &path)?;
                    }
                    // 已核实目录因未记录残项而非空时，置删除位会被系统以
                    // DirectoryNotEmpty 拒绝；提前返回会让整棵暂存树残留，
                    // 先安全清空残项（绝不跟随重解析点）再删除本项。
                    if let Err(error) = disposition(&f) {
                        if !directory || error.kind() != io::ErrorKind::DirectoryNotEmpty {
                            return Err(error);
                        }
                        let identity = entry(Path::new(""), &f)?.identity;
                        let (parent, name) = self.target(&path)?;
                        let dir = child(&parent, &name, 0x21, true, 1, false)?;
                        if entry(Path::new(""), &dir)?.identity != identity {
                            return Err(changed());
                        }
                        self.sweep(&dir, 0)?;
                        disposition(&f)?;
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => (),
                Err(e) => return Err(e),
            }
        }
        // B6：发布前被外部塞入的未记录条目会阻止暂存根删除；按目录遍历
        // 兜底清理（绝不跟随重解析点），保证拒绝发布后暂存仍然干净。
        self.sweep(&self.dir, 0)?;
        disposition(&self.dir)
    }
    /// B6/B7：删除未记录的残留条目；目录递归清理，重解析点只删链接本身。
    fn sweep(&self, dir: &File, depth: usize) -> io::Result<()> {
        if depth > MAX_CLONE_DEPTH {
            return Err(invalid("暂存目录嵌套过深"));
        }
        let mut after = None;
        loop {
            let page = list_dir(dir, after.as_deref(), 128)?;
            if page.is_empty() {
                return Ok(());
            }
            after = page.last().map(|e| e.name.clone());
            for item in page {
                let name = OsStr::new(&item.name);
                if item.kind == EntryKind::Other {
                    // 重解析点或特殊对象：只删除条目本身，绝不进入目标。
                    let file = child_shared(dir, name, DELETE, false, 1, true, 3)?;
                    disposition(&file)?;
                    continue;
                }
                let directory = item.kind == EntryKind::Directory;
                let file = child_shared(
                    dir,
                    name,
                    DELETE | if directory { 0x21 } else { 0 },
                    directory,
                    1,
                    false,
                    3,
                )?;
                if directory {
                    self.sweep(&file, depth + 1)?;
                } else if file.metadata()?.file_attributes() & 0x1 != 0 {
                    // 清理句柄缺 FILE_WRITE_ATTRIBUTES 时剥离只读会被拒绝；
                    // 以附加权限重开并复核身份一致后再剥离，照常设置删除位。
                    let current = entry(Path::new(""), &file)?;
                    let writable = reopen_writable(dir, name, &current.identity)?;
                    // B3：未记录残项若是同卷目录外的只读硬链接，剥离会
                    // 篡改外部原件；保留只读并明确报清理失败。
                    clear_readonly_unlinked(&writable, current.kind, &item.name)?;
                }
                disposition(&file)?;
            }
        }
    }
}

pub(super) fn delete(path: &Path, directory: bool, expected: Option<&str>) -> io::Result<()> {
    let (parent, name) = target(path)?;
    let file = child(&parent, &name, DELETE, false, 1, false)?;
    let actual = entry(path, &file)?;
    if expected.is_some_and(|id| id != actual.identity) {
        return Err(changed());
    }
    if (actual.kind == EntryKind::Directory) != directory {
        return Err(invalid("file/directory mismatch"));
    }
    let yes: u8 = 1;
    if unsafe { SetFileInformationByHandle(file.as_raw_handle(), 4, (&yes as *const u8).cast(), 1) }
        == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}
