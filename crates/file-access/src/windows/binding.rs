use super::*;

pub(super) fn proof(file: &File) -> io::Result<DirectoryProof> {
    let meta = file.metadata()?;
    let observed = entry(Path::new(""), file)?;
    if observed.kind != EntryKind::Directory {
        return Err(invalid("目标不是可用的普通目录"));
    }
    Ok(DirectoryProof {
        identity: observed.identity,
        birth: (meta.creation_time() != 0).then(|| meta.creation_time().to_string()),
    })
}

pub(super) fn final_path(file: &File) -> io::Result<String> {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetFinalPathNameByHandleW(
            handle: *mut std::ffi::c_void,
            path: *mut u16,
            size: u32,
            flags: u32,
        ) -> u32;
    }
    let mut buffer = [0u16; 4097];
    let length = unsafe {
        GetFinalPathNameByHandleW(
            file.as_raw_handle(),
            buffer.as_mut_ptr(),
            buffer.len() as u32,
            0,
        )
    } as usize;
    if length == 0 {
        return Err(io::Error::last_os_error());
    }
    if length >= buffer.len() {
        return Err(invalid("实际 Windows 目录路径过长"));
    }
    let path = String::from_utf16(&buffer[..length])
        .map_err(|_| invalid("实际 Windows 目录路径不是有效 Unicode"))?;
    path_arg(&path)?;
    Ok(path)
}
