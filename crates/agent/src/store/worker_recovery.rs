use super::{Installed, Store, check_dir, check_file, is_digest, sync_directory, worker_filename};
use anyhow::{Context, Result, ensure};
use std::{
    fs::{self, File},
    io,
    os::windows::{fs::OpenOptionsExt, io::AsRawHandle},
    path::Path,
};
use windows_sys::Win32::{
    Foundation::HANDLE,
    Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT,
        FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ, FILE_WRITE_DATA, GetDriveTypeW,
        GetFileInformationByHandle, GetFinalPathNameByHandleW, GetVolumeInformationByHandleW,
        VOLUME_NAME_GUID,
    },
};

impl Store {
    // 仅供显式的离线待卸载重试调用；调用方持有节点独占锁，不会有新 Worker 启动。
    pub(crate) fn confirm_legacy_worker_exits(
        &self,
        id: &str,
        installed: &Installed,
    ) -> Result<()> {
        ensure!(
            installed.uninstall_pending && !installed.enabled,
            "插件 {id} 未处于待卸载状态"
        );
        let bucket = self.bucket(id);
        match fs::symlink_metadata(&bucket) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            result => {
                result?;
            }
        }
        check_dir(&self.state.join("plugins"))?;
        check_dir(&bucket)?;
        let mut markers = Vec::new();
        let mut versions = Vec::new();
        for entry in fs::read_dir(&bucket)? {
            let entry = entry?;
            let name = entry.file_name();
            let name = name.to_str().context("插件版本目录存在无法识别的名称")?;
            if let Some(number) = name
                .strip_prefix("worker-")
                .and_then(|n| n.strip_suffix(".running"))
            {
                let path = entry.path();
                check_file(&path)?;
                ensure!(
                    number
                        .parse::<u64>()
                        .is_ok_and(|n| n > 0 && n.to_string() == number)
                        && fs::symlink_metadata(&path)?.len() == 0,
                    "无法识别插件 {id} 的 Worker 标记 {name}"
                );
                markers.push(path);
            } else {
                versions.push(entry.path());
            }
        }
        if markers.is_empty() {
            return Ok(());
        }
        self.verify(&installed.active)?;
        if let Some(previous) = &installed.previous {
            self.verify(previous)?;
        }
        // 旧标记不含载荷摘要。正常安装只增加不可变的版本目录，且清理从不跨过
        // 存活标记；必须检查所有保留载荷，包括活动/回退记录之外的历史版本。
        let mut probes = Vec::new();
        for dir in versions {
            ensure!(
                dir.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(is_digest),
                "插件 {id} 的版本目录有未知内容，无法确认旧 Worker 已退出"
            );
            check_dir(&dir)?;
            let binary = dir.join(worker_filename());
            for entry in fs::read_dir(&dir)? {
                ensure!(
                    entry?.file_name() == worker_filename(),
                    "插件 {id} 的版本目录有未知文件，无法确认旧 Worker 已退出"
                );
            }
            probes.push(open_idle_image(&binary).with_context(|| {
                format!("无法确认插件 {id} 的保留映像已退出：{}；待卸载记录保留，请在载荷完整且旧 Worker 退出后重试", binary.display())
            })?);
        }
        ensure!(!probes.is_empty(), "没有可确认的 Worker 映像");
        for marker in markers {
            fs::remove_file(marker)?;
        }
        sync_directory(&bucket)?;
        // 保留文件句柄到标记提交；之后由正常卸载逻辑清除版本目录。
        drop(probes);
        Ok(())
    }
}

fn open_idle_image(path: &Path) -> Result<File> {
    check_file(path)?;
    // FILE_WRITE_DATA 会触发 NTFS 的映像节检查；仅读或请求 DELETE 不构成同样的证据。
    // OPEN_EXISTING，不创建、不截断、不写入。打开期间拒绝其他写入和文件改名。
    let file = File::options()
        .access_mode(FILE_WRITE_DATA)
        .share_mode(FILE_SHARE_READ)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)?;
    let handle = file.as_raw_handle() as HANDLE;
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    if unsafe { GetFileInformationByHandle(handle, &mut info) } == 0 {
        return Err(io::Error::last_os_error().into());
    }
    ensure!(
        info.dwFileAttributes & (FILE_ATTRIBUTE_DIRECTORY | FILE_ATTRIBUTE_REPARSE_POINT) == 0
            && info.nNumberOfLinks == 1,
        "Worker 载荷不是独占名称的普通文件"
    );
    check_local_ntfs(handle)?;
    Ok(file)
}

fn check_local_ntfs(handle: HANDLE) -> Result<()> {
    let mut normalized = vec![0u16; 32_768];
    let length = unsafe {
        GetFinalPathNameByHandleW(
            handle,
            normalized.as_mut_ptr(),
            normalized.len() as u32,
            VOLUME_NAME_GUID,
        )
    } as usize;
    if length == 0 {
        return Err(io::Error::last_os_error()).context("不能识别 Worker 载荷的本机卷");
    }
    ensure!(length < normalized.len(), "无法完整识别 Worker 载荷路径");
    let path = &normalized[..length];
    let prefix: Vec<_> = r"\\?\Volume{".encode_utf16().collect();
    ensure!(path.starts_with(&prefix), "Worker 载荷不在可核验的本机卷");
    let end = path
        .iter()
        .position(|&c| c == b'}' as u16)
        .context("Worker 载荷卷标识不完整")?;
    ensure!(
        path.get(end + 1) == Some(&(b'\\' as u16)),
        "Worker 载荷卷路径无效"
    );
    let mut root = path[..end + 2].to_vec();
    root.push(0);
    // GetDriveTypeW 的 DRIVE_FIXED；仅对本机固定卷上的 NTFS 使用该恢复证据。
    const DRIVE_FIXED: u32 = 3;
    ensure!(
        unsafe { GetDriveTypeW(root.as_ptr()) } == DRIVE_FIXED,
        "Worker 载荷不在本机固定卷"
    );
    let mut fs_name = [0u16; 32];
    if unsafe {
        GetVolumeInformationByHandleW(
            handle,
            std::ptr::null_mut(),
            0,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            fs_name.as_mut_ptr(),
            fs_name.len() as u32,
        )
    } == 0
    {
        return Err(io::Error::last_os_error()).context("不能识别 Worker 载荷的文件系统");
    }
    ensure!(
        fs_name[..5] == [b'N' as u16, b'T' as u16, b'F' as u16, b'S' as u16, 0],
        "旧 Worker 标记只能使用本机 NTFS 映像验证"
    );
    Ok(())
}
