use std::{
    fs,
    io::{self, Read, Write},
    path::Path,
};

use serde::{Serialize, de::DeserializeOwned};
use tempfile::NamedTempFile;
use thiserror::Error;
use zeroize::Zeroizing;

const MAX_STATE_BYTES: usize = 1024 * 1024;

#[derive(Debug, Error)]
pub enum StateError {
    #[error("无法读取或写入节点状态文件：{0}")]
    Io(#[from] io::Error),
    #[error("节点状态文件格式无效")]
    InvalidState,
    #[error("节点状态目录或文件不是受保护的普通目录或文件")]
    NotPrivate,
    #[error("无法获取系统安全随机数")]
    Random,
    #[error("无法生成节点自签证书")]
    GenerateCertificate,
    #[error("TLS 证书链或私钥无效，或两者不匹配")]
    InvalidIdentity,
    #[error(
        "节点接入地址必须为与监听模式一致的 http:// 或 https:// 地址，不得含用户信息、路径或查询"
    )]
    InvalidEndpoint,
}

pub(crate) fn private_dir(path: &Path) -> Result<(), StateError> {
    let meta = fs::symlink_metadata(path)?;
    if !meta.is_dir() || redirected(&meta) || shared(&meta) {
        return Err(StateError::NotPrivate);
    }
    Ok(())
}

pub(crate) fn private_file(path: &Path) -> Result<(), StateError> {
    let meta = fs::symlink_metadata(path)?;
    if !meta.is_file() || redirected(&meta) || shared(&meta) {
        return Err(StateError::NotPrivate);
    }
    Ok(())
}

#[cfg(unix)]
fn shared(meta: &fs::Metadata) -> bool {
    use std::os::unix::fs::PermissionsExt;
    meta.permissions().mode() & 0o077 != 0
}

#[cfg(not(unix))]
fn shared(_: &fs::Metadata) -> bool {
    // Windows 的 DACL 由 state 目录所有者配置，新文件继承其权限。
    false
}

#[cfg(windows)]
fn redirected(meta: &fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
    meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
}

#[cfg(not(windows))]
fn redirected(meta: &fs::Metadata) -> bool {
    meta.file_type().is_symlink()
}

pub(crate) fn read_bytes(path: &Path) -> Result<Zeroizing<Vec<u8>>, StateError> {
    if !fs::metadata(path)?.is_file() {
        return Err(StateError::InvalidState);
    }
    let mut bytes = Zeroizing::new(Vec::new());
    let f = fs::File::open(path)?;
    if !f.metadata()?.is_file() {
        return Err(StateError::InvalidState);
    }
    f.take((MAX_STATE_BYTES + 1) as u64)
        .read_to_end(&mut bytes)?;
    if bytes.len() > MAX_STATE_BYTES {
        return Err(StateError::InvalidState);
    }
    Ok(bytes)
}

pub(crate) fn read_json<T: DeserializeOwned>(path: &Path) -> Result<T, StateError> {
    serde_json::from_slice(&read_bytes(path)?).map_err(|_| StateError::InvalidState)
}

pub(crate) fn write_json<T: Serialize>(
    dir: &Path,
    path: &Path,
    data: &T,
    replace: bool,
) -> Result<(), StateError> {
    let bytes = Zeroizing::new(serde_json::to_vec(data).map_err(|_| StateError::InvalidState)?);
    let mut file = NamedTempFile::new_in(dir)?;
    file.write_all(&bytes)?;
    file.as_file().sync_all()?;
    if replace {
        file.persist(path).map_err(|err| err.error)?;
    } else {
        file.persist_noclobber(path).map_err(|err| err.error)?;
    }
    #[cfg(unix)]
    fs::File::open(dir)?.sync_all()?;
    Ok(())
}
