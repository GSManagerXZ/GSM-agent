#[cfg(target_os = "linux")]
#[path = "signing/unix.rs"]
mod platform;
#[cfg(windows)]
#[path = "signing/windows.rs"]
mod platform;

use crate::release::{MAX_SIGNING_KEY_BYTES, PUBLIC_KEY_ENV, SIGNING_KEY_ENV};
use anyhow::{Context, Result, ensure};
use gsm_release_package::{ReleasePublicKey, parse_public_key, release_public_key_from_pkcs8};
use ring::{rand::SystemRandom, signature::Ed25519KeyPair};
use std::{
    env,
    io::{self, Read, Write},
    path::{Path, PathBuf},
};

const OWNER_DIR: &str = "GSManager-Owner-Signing";
const OWNER_FILE: &str = "owner-release.pk8";
const DEV_DIR: &str = "GSManager-Dev-Signing";
const DEV_FILE: &str = "dev-release.pk8";

pub struct Development {
    pub public: ReleasePublicKey,
    pub key: Vec<u8>,
}

impl Development {
    pub fn resolve() -> Result<Self> {
        let explicit = env::var_os(SIGNING_KEY_ENV);
        let trusted = env::var_os(PUBLIC_KEY_ENV)
            .map(|value| parse_public_key(value.to_str().context("显式发行公钥不是 UTF-8")?))
            .transpose()?;
        resolve(
            explicit.as_deref().map(Path::new),
            trusted,
            state_base,
            generate,
        )
    }
}

fn state_base() -> Result<PathBuf> {
    #[cfg(windows)]
    let base = env::var_os("LOCALAPPDATA").map(PathBuf::from);
    #[cfg(target_os = "linux")]
    let base = env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .or_else(|| {
            env::var_os("HOME")
                .map(PathBuf::from)
                .filter(|path| path.is_absolute())
                .map(|path| path.join(".local/share"))
        });
    base.filter(|path| path.is_absolute())
        .context("无法确定用户私有签名目录；请恢复用户目录配置或显式配置签名私钥后重试")
}

fn checked_key(key: Vec<u8>, trusted: Option<ReleasePublicKey>) -> Result<Development> {
    let public = release_public_key_from_pkcs8(&key)?;
    ensure!(
        trusted.is_none_or(|trusted| trusted == public),
        "签名私钥与显式 GSM_RELEASE_PUBLIC_KEY_HEX 不匹配；未替换密钥，请核对配置后重试"
    );
    Ok(Development { public, key })
}

fn resolve(
    explicit: Option<&Path>,
    trusted: Option<ReleasePublicKey>,
    base: impl FnOnce() -> Result<PathBuf>,
    generate: impl FnOnce() -> Result<Vec<u8>>,
) -> Result<Development> {
    if let Some(path) = explicit {
        ensure!(!path.as_os_str().is_empty(), "显式签名私钥文件设置为空");
        let path = std::path::absolute(path).context("无法解析显式签名私钥位置")?;
        let parent = path.parent().context("显式签名私钥缺少父目录")?;
        ensure!(platform::base(parent, false)?, "显式签名私钥目录不存在");
        let key = read_key(&path)?.context("找不到显式签名私钥；请恢复原文件后重试")?;
        return checked_key(key, trusted).context("无法使用显式签名私钥");
    }
    let base = base()?;
    let owner = base.join(OWNER_DIR);
    let development = base.join(DEV_DIR);
    if platform::base(&base, false)? {
        // 保留已存在的所有者身份；一旦发现其损坏或不匹配就停止，不回退到另一把钥匙。
        for (dir, name, source) in [
            (&owner, OWNER_FILE, "本机所有者签名私钥"),
            (&development, DEV_FILE, "本机开发签名私钥"),
        ] {
            let existing = (|| -> Result<_> {
                if let Some(_directory) = platform::directory(dir)? {
                    return read_key(&dir.join(name));
                }
                Ok(None)
            })()
            .with_context(|| format!("无法读取{source}；请检查权限后重试"))?;
            if let Some(key) = existing {
                return checked_key(key, trusted).with_context(|| format!("无法使用{source}"));
            }
        }
    }
    ensure!(
        trusted.is_none(),
        "已显式配置发行公钥但找不到签名私钥；请恢复原私钥或设置 GSM_RELEASE_SIGNING_KEY 后重试"
    );
    ensure!(platform::base(&base, true)?, "无法建立用户私有签名位置");
    platform::create_directory(&development).context("无法建立本机开发签名目录")?;
    let _directory = platform::directory(&development)?.context("开发签名目录未创建")?;
    let path = development.join(DEV_FILE);
    if let Some(key) = read_key(&path)? {
        return checked_key(key, None);
    }
    let key = generate()?;
    let mut temp = tempfile::Builder::new()
        .prefix(".pending-")
        .make_in(&development, platform::create_file)
        .map_err(|error| error.kind())
        .map_err(io::Error::from)
        .context("无法创建私有签名临时文件")?;
    temp.write_all(&key).context("无法写入开发签名私钥")?;
    temp.as_file().sync_all().context("无法同步开发签名私钥")?;
    match platform::publish(temp, &path) {
        Ok(()) => platform::sync_directory(&_directory).context("无法同步开发签名目录")?,
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => (),
        Err(error) => return Err(error).context("无法原子发布开发签名私钥；未替换已有密钥"),
    }
    // 初次并发构建只有获胜者的文件生效；所有调用都使用实际已发布的身份。
    checked_key(read_key(&path)?.context("已发布的开发签名私钥缺失")?, None)
}

fn read_key(path: &Path) -> Result<Option<Vec<u8>>> {
    let file = match platform::open_file(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error).context("无法打开非链接的签名私钥文件"),
    };
    platform::check_file(&file).context("签名私钥须是当前用户所有的非链接私有文件")?;
    let mut key = Vec::new();
    file.take(MAX_SIGNING_KEY_BYTES + 1)
        .read_to_end(&mut key)
        .context("无法读取签名私钥内容")?;
    ensure!(
        !key.is_empty() && key.len() as u64 <= MAX_SIGNING_KEY_BYTES,
        "签名私钥为空或超过大小上限"
    );
    Ok(Some(key))
}

pub(super) fn generate() -> Result<Vec<u8>> {
    let pkcs8 = Ed25519KeyPair::generate_pkcs8(&SystemRandom::new())
        .map_err(|_| anyhow::anyhow!("无法从系统随机源生成 Ed25519 开发私钥"))?;
    Ok(pkcs8.as_ref().to_vec())
}

#[cfg(test)]
mod tests;
