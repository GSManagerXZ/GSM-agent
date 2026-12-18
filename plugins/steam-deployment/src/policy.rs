//! 调用方持有账号租约，或仅操作当前任务独占的临时副本。
use anyhow::{Context, Result, ensure};
use std::{
    fs,
    io::{self, Write},
    path::Path,
};

pub(crate) const CONTENT: &[u8] =
    b"BootStrapperInhibitAll=enable\nBootStrapperForceSelfUpdate=disable\n";
const CONFLICT: &str =
    "[STEAM_CONFIG_CONFLICT] 私有 SteamCMD 配置或归属标记已改变；未覆盖，请核对 steam.cfg 后重试";

fn regular(path: &Path) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e.into()),
        Ok(meta) => {
            ensure!(meta.is_file(), CONFLICT);
            #[cfg(windows)]
            {
                use std::os::windows::fs::MetadataExt;
                ensure!(meta.file_attributes() & 0x400 == 0, CONFLICT);
            }
            Ok(true)
        }
    }
}

// 标记与配置是同一文件的两个目录项。仅内容相同不足以证明是插件创建的。
pub(crate) fn apply(root: &Path, disabled: bool) -> Result<()> {
    let cfg = root.join("steam.cfg");
    let owner = root.join(".gsm-steam.cfg");
    let marked = regular(&owner)?;
    let exists = regular(&cfg)?;
    if marked {
        ensure!(
            fs::metadata(&owner)?.len() == CONTENT.len() as u64 && fs::read(&owner)? == CONTENT,
            CONFLICT
        );
    }
    if exists {
        ensure!(
            marked
                && gsm_steam_maintenance::object_id(&owner)?
                    == gsm_steam_maintenance::object_id(&cfg)?,
            CONFLICT
        );
    }
    if disabled && !exists {
        if !marked {
            let mut stage = tempfile::NamedTempFile::new_in(root)?;
            stage.write_all(CONTENT)?;
            stage.as_file().sync_all()?;
            stage.persist_noclobber(&owner)?;
        }
        fs::hard_link(&owner, &cfg).context("[STEAM_CONFIG_CONFLICT] 无法在私有工具目录创建受管配置硬链接；请核对目录和文件系统后重试")?;
    } else if !disabled && marked {
        if exists {
            fs::remove_file(cfg)?;
        }
        fs::remove_file(owner)?;
    }
    Ok(())
}

#[cfg(target_os = "linux")]
pub(crate) fn existing(profile: &Path, disabled: bool) -> Result<()> {
    // 旧 Docker 不懂归属标记，显式关闭时在已获独占的缓存中撤销上次策略。
    let root = profile.join("steamcmd");
    match fs::symlink_metadata(&root) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        meta => ensure!(meta?.is_dir(), CONFLICT),
    }
    if !disabled || regular(&root.join("steam.cfg"))? {
        apply(&root, disabled)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_remove_our_unmodified_config() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let dir = temp.path();
        let cfg = dir.join("steam.cfg");
        apply(dir, true)?;
        apply(dir, true)?;
        assert_eq!(fs::read(&cfg)?, CONTENT);
        apply(dir, false)?;
        apply(dir, false)?;
        assert!(!cfg.exists());
        fs::write(&cfg, CONTENT)?;
        assert!(apply(dir, false).is_err());
        assert!(apply(dir, true).is_err());
        fs::remove_file(&cfg)?;
        apply(dir, true)?;
        fs::write(&cfg, "custom")?;
        for disabled in [true, false] {
            assert!(apply(dir, disabled).is_err());
        }
        assert_eq!(fs::read(&cfg)?, b"custom");
        Ok(())
    }
}
