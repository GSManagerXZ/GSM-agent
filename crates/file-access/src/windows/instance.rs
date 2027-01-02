//! 文件实例的根及每级父目录在同一操作内禁止共享删除，不借绝对路径操作叶对象。
use super::*;
use crate::windows::binding::{final_path, proof};

#[derive(Clone)]
pub(in crate::windows) struct Instance(DirectoryBinding);

pub(super) fn staging_name(name: &str) -> bool {
    name.get(..11)
        .is_some_and(|p| p.eq_ignore_ascii_case(".gsm-stage-"))
        && name
            .get(11..)
            .is_some_and(|v| v.len() == 32 && v.bytes().all(|b| b.is_ascii_hexdigit()))
}

fn parts(path: &str) -> io::Result<Vec<&str>> {
    if path.is_empty() {
        return Ok(vec![]);
    }
    let parts = relative_components(path)?;
    if parts
        .iter()
        .any(|part| !stage_component(part) || staging_name(part))
    {
        return Err(invalid("实例路径包含 Windows 特殊名称或内部暂存名"));
    }
    Ok(parts)
}

pub(super) fn canonical(file: &File, name: &OsStr) -> io::Result<()> {
    if Path::new(&final_path(file)?).file_name() != Some(name) {
        return Err(denied("请使用实际文件名，不接受 Windows 别名或短路径"));
    }
    Ok(())
}

fn query<T>(file: &File, class: i32) -> io::Result<T> {
    let mut info = std::mem::MaybeUninit::<T>::zeroed();
    if unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle(),
            class,
            info.as_mut_ptr().cast(),
            size_of::<T>() as u32,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { info.assume_init() })
}

pub(super) fn unlinked(file: &File, kind: EntryKind) -> io::Result<bool> {
    #[repr(C)]
    struct Standard {
        allocation: i64,
        eof: i64,
        links: u32,
        delete_pending: u8,
        directory: u8,
    }
    Ok(kind != EntryKind::File || query::<Standard>(file, 1)?.links == 1)
}

pub(super) fn change_revision(file: &File, entry: &mut Entry) -> io::Result<()> {
    #[repr(C)]
    struct Basic {
        creation: i64,
        access: i64,
        write: i64,
        change: i64,
        attrs: u32,
    }
    let change = query::<Basic>(file, 0)?.change;
    entry.revision.push_str(&format!(":{change}"));
    Ok(())
}

pub(super) fn regular(file: &File, name: &OsStr) -> io::Result<Entry> {
    let mut item = entry(Path::new(name), file)?;
    if item.kind == EntryKind::Other || !unlinked(file, item.kind)? {
        return Err(denied("不访问硬链接、重解析点或特殊文件"));
    }
    change_revision(file, &mut item)?;
    Ok(item)
}

pub(super) fn preserve(original: &File, dest: &File) -> io::Result<()> {
    #[link(name = "advapi32")]
    unsafe extern "system" {
        fn GetKernelObjectSecurity(
            handle: *mut c_void,
            flags: u32,
            data: *mut u8,
            len: u32,
            needed: *mut u32,
        ) -> i32;
        fn SetKernelObjectSecurity(handle: *mut c_void, flags: u32, data: *const u8) -> i32;
        fn GetSecurityDescriptorOwner(
            data: *const u8,
            sid: *mut *mut c_void,
            defaulted: *mut i32,
        ) -> i32;
        fn GetSecurityDescriptorGroup(
            data: *const u8,
            sid: *mut *mut c_void,
            defaulted: *mut i32,
        ) -> i32;
        fn EqualSid(a: *mut c_void, b: *mut c_void) -> i32;
    }
    fn security(file: &File) -> io::Result<Vec<u8>> {
        let mut data = vec![0u8; 64 * 1024];
        let mut needed = 0;
        if unsafe {
            GetKernelObjectSecurity(
                file.as_raw_handle(),
                7,
                data.as_mut_ptr(),
                data.len() as u32,
                &mut needed,
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(data)
    }
    let attr = original.metadata()?.file_attributes();
    if attr & (0x1 | 0x4000) != 0 {
        return Err(unsupported("不能安全替换只读或加密文件"));
    }
    let mut streams = [0u64; 128];
    if unsafe {
        GetFileInformationByHandleEx(
            original.as_raw_handle(),
            7,
            streams.as_mut_ptr().cast(),
            size_of_val(&streams) as u32,
        )
    } == 0
    {
        // 缓冲区不足也不能证明只有默认数据流。
        return Err(io::Error::last_os_error());
    }
    let raw =
        unsafe { std::slice::from_raw_parts(streams.as_ptr().cast::<u8>(), size_of_val(&streams)) };
    let next = u32::from_ne_bytes(raw[..4].try_into().unwrap());
    let len = u32::from_ne_bytes(raw[4..8].try_into().unwrap()) as usize;
    let default: Vec<u8> = "::$DATA"
        .encode_utf16()
        .flat_map(u16::to_ne_bytes)
        .collect();
    if next != 0 || len != default.len() || raw[24..24 + default.len()] != default {
        return Err(unsupported("文件有替代数据流，不能安全地用文本编辑替换"));
    }
    let old = security(original)?;
    let new = security(dest)?;
    for query in [GetSecurityDescriptorOwner, GetSecurityDescriptorGroup] {
        let (mut from, mut to, mut defaulted) = (std::ptr::null_mut(), std::ptr::null_mut(), 0);
        if unsafe {
            query(old.as_ptr(), &mut from, &mut defaulted) == 0
                || query(new.as_ptr(), &mut to, &mut defaulted) == 0
        } {
            return Err(io::Error::last_os_error());
        }
        if from.is_null() || to.is_null() || unsafe { EqualSid(from, to) == 0 } {
            return Err(unsupported("条件保存不能保留原文件所有者或组，未替换"));
        }
    }
    if unsafe { SetKernelObjectSecurity(dest.as_raw_handle(), 4, old.as_ptr()) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

impl Instance {
    pub(in crate::windows) fn new(binding: &DirectoryBinding) -> io::Result<Self> {
        let scope = Self(binding.clone());
        scope.pin(&[])?;
        Ok(scope)
    }

    fn pin(&self, dirs: &[&str]) -> io::Result<Vec<File>> {
        let (volume, components) = split(path_arg(&self.0.file_path)?)?;
        if components.is_empty() {
            return Err(denied("盘符或共享根不能作为实例工作目录"));
        }
        let mut pins = vec![volume];
        for name in &components {
            let file = child_shared(pins.last().unwrap(), name, 0x21, true, 1, false, 3)?;
            canonical(&file, name)?;
            pins.push(file);
        }
        let root = pins.last().unwrap();
        if proof(root)? != self.0.proof || final_path(root)? != self.0.host_path {
            return Err(changed());
        }
        for name in dirs {
            let name = OsStr::new(name);
            let dir = child_shared(pins.last().unwrap(), name, 0x21, true, 1, false, 3)?;
            canonical(&dir, name)?;
            pins.push(dir);
        }
        Ok(pins)
    }

    fn target<'a>(&self, path: &'a str) -> io::Result<(Vec<File>, &'a OsStr)> {
        let parts = parts(path)?;
        let (&name, dirs) = parts
            .split_last()
            .ok_or_else(|| invalid("不允许更改实例根目录"))?;
        Ok((self.pin(dirs)?, OsStr::new(name)))
    }

    pub(in crate::windows) fn stat(&self, path: &str) -> io::Result<Entry> {
        if path.is_empty() {
            return regular(self.pin(&[])?.last().unwrap(), OsStr::new(""));
        }
        let (pins, name) = self.target(path)?;
        let file = child_shared(pins.last().unwrap(), name, 0, false, 1, false, 1)?;
        canonical(&file, name)?;
        regular(&file, name)
    }

    pub(in crate::windows) fn read(&self, path: &str) -> io::Result<Reader> {
        let (pins, name) = self.target(path)?;
        let file = child_shared(pins.last().unwrap(), name, 1, false, 1, false, 1)?;
        canonical(&file, name)?;
        let metadata = regular(&file, name)?;
        if metadata.kind != EntryKind::File {
            return Err(invalid("目标不是普通文件"));
        }
        Ok(Reader {
            file,
            metadata,
            pins,
        })
    }

    pub(in crate::windows) fn list(
        &self,
        path: &str,
        after: Option<&str>,
        limit: usize,
    ) -> io::Result<Vec<Entry>> {
        let pins = self.pin(&parts(path)?)?;
        list_inner(pins.last().unwrap(), after, limit, true)
    }

    pub(in crate::windows) fn metadata_page(
        &self,
        path: &str,
        cursor: &mut MetadataCursor,
    ) -> io::Result<MetadataPage> {
        let pins = self.pin(&parts(path)?)?;
        let dir = pins.last().unwrap();
        // 片间只保留允许共享删除的枚举句柄；续读前逐层重新固定并核对目录对象。
        if cursor.handle.is_none() {
            let (root, parts) = split(Path::new(&final_path(dir)?))?;
            cursor.handle = Some(descend(root, &parts)?);
        }
        let handle = cursor.handle.as_ref().unwrap();
        if proof(handle)? != proof(dir)? {
            return Err(changed());
        }
        let mut entries = Vec::new();
        let more = names_chunk(handle, true, Some(cursor.offset == 0), &mut |name| {
            let file = match child(dir, OsStr::new(name), 0, false, 1, true) {
                Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
                r => r?,
            };
            let item = entry(Path::new(name), &file)?;
            if item.kind != EntryKind::Other {
                entries.push((name.to_owned(), item.kind, item.size));
            }
            Ok(())
        })?;
        if !more {
            cursor.handle = None;
        }
        Ok(MetadataPage {
            entries,
            next: more.then_some(1),
        })
    }

    pub(in crate::windows) fn writer(&self, path: &str, mode: WriteMode) -> io::Result<Stage> {
        let (pins, name) = self.target(path)?;
        let parent = pins.last().unwrap();
        let revision = match mode {
            WriteMode::Replace => return Err(invalid("实例操作不支持无条件覆盖")),
            WriteMode::CreateNew => {
                match child(parent, name, 0, false, 1, true) {
                    Ok(_) => return Err(io::ErrorKind::AlreadyExists.into()),
                    Err(e) if e.kind() == io::ErrorKind::NotFound => (),
                    Err(e) => return Err(e),
                }
                None
            }
            WriteMode::IfRevision(revision) => {
                let file = child_shared(parent, name, 1, false, 1, false, 1)?;
                canonical(&file, name)?;
                let observed = regular(&file, name)?;
                if observed.kind != EntryKind::File || observed.revision != revision {
                    return Err(changed());
                }
                Some(revision)
            }
        };
        Stage::new_inner(parent.try_clone()?, name.into(), pins, revision, true)
    }

    pub(in crate::windows) fn mkdir(&self, path: &str) -> io::Result<()> {
        let (pins, name) = self.target(path)?;
        child(pins.last().unwrap(), name, 0, true, 2, false).map(drop)
    }

    pub(in crate::windows) fn directory_proof(
        &self,
        path: &str,
    ) -> io::Result<crate::DirectoryProof> {
        proof(self.pin(&parts(path)?)?.last().unwrap())
    }
    pub(in crate::windows) fn rename_checked(
        &self,
        from: &str,
        to: &str,
        expected: Option<&crate::DirectoryProof>,
    ) -> io::Result<()> {
        let (old, source) = self.target(from)?;
        let (new, dest) = self.target(to)?;
        let file = child_shared(old.last().unwrap(), source, DELETE, false, 1, false, 1)?;
        canonical(&file, source)?;
        regular(&file, source)?;
        if let Some(expected) = expected
            && proof(&file)? != *expected
        {
            return Err(changed());
        }
        rename_handle(&file, new.last().unwrap(), dest)
    }

    pub(in crate::windows) fn rename(
        &self,
        from: &str,
        to: &str,
        expected: Option<&str>,
        replacement: Option<&str>,
    ) -> io::Result<()> {
        let (old, source) = self.target(from)?;
        let (new, dest) = self.target(to)?;
        let file = child_shared(old.last().unwrap(), source, DELETE, false, 1, false, 1)?;
        canonical(&file, source)?;
        let actual = regular(&file, source)?;
        if expected.is_some_and(|v| v != actual.revision) {
            return Err(changed());
        }
        if let Some(revision) = replacement {
            if actual.kind != EntryKind::File {
                return Err(changed());
            }
            // 移动保留源文件自身的 ACL；同一源句柄一直禁止共享写入和删除。
            let backup = replace_handle(&file, new.last().unwrap(), dest, revision, false, None)?;
            return discard_backup(backup);
        }
        rename_handle(&file, new.last().unwrap(), dest)
    }

    pub(in crate::windows) fn delete(
        &self,
        path: &str,
        directory: bool,
        expected: Option<&str>,
    ) -> io::Result<()> {
        let (pins, name) = self.target(path)?;
        let file = child_shared(pins.last().unwrap(), name, DELETE, directory, 1, false, 0)?;
        canonical(&file, name)?;
        let actual = regular(&file, name)?;
        if (actual.kind == EntryKind::Directory) != directory
            || expected.is_some_and(|id| id != actual.identity)
        {
            return Err(changed());
        }
        disposition(&file)
    }

    pub(in crate::windows) fn directory(&self, path: &str) -> io::Result<TreeStage> {
        if path.is_empty() {
            let pins = self.pin(&[])?;
            return TreeStage::new(None, Some(pins.last().unwrap().try_clone()?), pins, false);
        }
        let (pins, name) = self.target(path)?;
        let parent = pins.last().unwrap();
        let merge = match child_shared(parent, name, 0x21, true, 1, false, 3) {
            Ok(dir) => {
                canonical(&dir, name)?;
                Some(dir)
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => None,
            Err(e) => return Err(e),
        };
        TreeStage::new(Some((parent.try_clone()?, name.into())), merge, pins, false)
    }
}
