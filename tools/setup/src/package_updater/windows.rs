use super::*;
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use windows_sys::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_OPEN_REPARSE_POINT,
};

pub(super) fn verify_management(service: &Service) -> Result<()> {
    ensure!(
        platform::updater_directory(&service.management(), false)?,
        "更新执行器管理目录不存在"
    );
    Ok(())
}

pub(super) fn verify_binary(_service: &Service, path: &Path) -> Result<bool> {
    platform::updater_file(path)
}

pub(super) fn verify_results(service: &Service) -> Result<bool> {
    platform::updater_directory(&results(service), false)
}

pub(super) fn ensure_results(service: &Service) -> Result<()> {
    platform::updater_directory(&results(service), true)?;
    Ok(())
}

pub(super) fn check_registration(_service: &Service) -> Result<()> {
    // 当前安装账户的 Agent 启动脱离的执行器；不登记系统服务或请求提权。
    Ok(())
}

pub(super) fn register(service: &Service) -> Result<()> {
    check_registration(service)
}

pub(super) fn unregister(_service: &Service) -> Result<()> {
    Ok(())
}

pub(super) fn open_input(service: &Service, directory: &str, name: &str) -> Result<Option<File>> {
    ensure!(
        directory == REQUEST_DIRECTORY || directory == UPLOADS,
        "更新输入目录不是内部固定目录"
    );
    ensure!(
        !name.is_empty()
            && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'.')
            && !matches!(name, "." | ".."),
        "更新输入名不是单一路径段"
    );
    let parent = service.state().join(directory);
    if !platform::updater_directory(&parent, false)? {
        return Ok(None);
    }
    let path = parent.join(name);
    if !platform::updater_file(&path)? {
        return Ok(None);
    }
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)?;
    let metadata = file.metadata()?;
    ensure!(
        metadata.is_file() && metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0,
        "更新输入须为不经过重解析点的常规文件"
    );
    Ok(Some(file))
}
