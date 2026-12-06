use super::digest;
use anyhow::{Context, Result, ensure};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeSet,
    ffi::OsString,
    fs::{self, Metadata},
    io,
    path::{Path, PathBuf},
};
use tempfile::TempDir;

pub(super) fn publish(
    candidate: TempDir,
    releases: &Path,
    archive: &str,
    entry: impl AsRef<Path>,
) -> Result<PathBuf> {
    let mut id = Sha256::new();
    id.update(digest(&candidate.path().join(archive))?);
    id.update(digest(&candidate.path().join(entry))?);
    let dest = releases.join(format!("release-{:x}", id.finalize()));
    match fs::symlink_metadata(&dest) {
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            match fs::rename(candidate.path(), &dest) {
                Ok(()) => return Ok(dest),
                // 两个工作区可指定同一输出目录；仅在另一个候选已发布时尝试复用。
                Err(_) if fs::symlink_metadata(&dest).is_ok() => {}
                Err(error) => return Err(error).context("无法发布离线包目录"),
            }
        }
        Err(error) => return Err(error).context("无法检查已有离线包目录"),
    }
    verify_tree(candidate.path(), &dest).with_context(|| {
        format!(
            "同摘要目录与本次构建不一致，未覆盖、未应用；请检查 {}",
            dest.display()
        )
    })?;
    Ok(dest)
}

fn is_link(meta: &Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        meta.file_attributes() & 0x400 != 0
    }
    #[cfg(not(windows))]
    meta.is_symlink()
}

fn names(path: &Path) -> io::Result<BTreeSet<OsString>> {
    fs::read_dir(path)?
        .map(|entry| entry.map(|entry| entry.file_name()))
        .collect()
}

fn verify_tree(expected: &Path, actual: &Path) -> Result<()> {
    let a = fs::symlink_metadata(expected)?;
    let b = fs::symlink_metadata(actual)?;
    ensure!(
        !is_link(&a) && !is_link(&b),
        "载荷包含链接：{}",
        actual.display()
    );
    if a.is_dir() && b.is_dir() {
        let entries = names(expected)?;
        ensure!(
            entries == names(actual)?,
            "目录条目不同：{}",
            actual.display()
        );
        for name in entries {
            verify_tree(&expected.join(&name), &actual.join(&name))?;
        }
    } else {
        ensure!(
            a.is_file()
                && b.is_file()
                && a.len() == b.len()
                && digest(expected)? == digest(actual)?,
            "文件内容或类型不同：{}",
            actual.display()
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            ensure!(
                a.permissions().mode() & 0o111 == b.permissions().mode() & 0o111,
                "文件执行权限不同：{}",
                actual.display()
            );
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn candidate(root: &Path, archive: &[u8], setup: &[u8]) -> Result<TempDir> {
        let dir = tempfile::tempdir_in(root)?;
        fs::write(dir.path().join("archive"), archive)?;
        fs::write(dir.path().join("setup"), setup)?;
        let payload = dir.path().join("payload");
        fs::create_dir(&payload)?;
        fs::write(payload.join("file"), b"payload")?;
        Ok(dir)
    }

    #[test]
    fn identical_releases_reuse_path_and_keep_legacy_output() -> Result<()> {
        let root = tempfile::tempdir()?;
        let root = root.path();
        fs::create_dir(root.join("r1-legacy"))?;
        let first = publish(candidate(root, b"a", b"s")?, root, "archive", "setup")?;
        assert_eq!(
            first,
            publish(candidate(root, b"a", b"s")?, root, "archive", "setup")?
        );
        assert_ne!(
            first,
            publish(candidate(root, b"a", b"t")?, root, "archive", "setup")?
        );
        assert_ne!(
            first,
            publish(candidate(root, b"b", b"s")?, root, "archive", "setup")?
        );
        assert!(root.join("r1-legacy").is_dir());
        assert_eq!(fs::read_dir(root)?.count(), 4);
        Ok(())
    }

    #[test]
    fn corrupt_payload_is_not_reused_or_replaced() -> Result<()> {
        let root = tempfile::tempdir()?;
        let root = root.path();
        let dest = publish(candidate(root, b"a", b"s")?, root, "archive", "setup")?;
        fs::write(dest.join("payload/file"), b"corrupt")?;
        assert!(publish(candidate(root, b"a", b"s")?, root, "archive", "setup").is_err());
        assert_eq!(fs::read(dest.join("payload/file"))?, b"corrupt");
        assert_eq!(fs::read_dir(root)?.count(), 1);
        Ok(())
    }
}
