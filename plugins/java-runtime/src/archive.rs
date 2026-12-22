use anyhow::{Context, Result, bail, ensure};
use flate2::read::GzDecoder;
use std::{
    fs::{self, File},
    io::{self, Read},
    path::{Component, Path, PathBuf},
};

fn member(name: &Path) -> Result<&Path> {
    let s = name.to_str().context("归档名称不是 UTF-8")?;
    ensure!(
        !s.contains(['\\', ':', '\0'])
            && name
                .components()
                .all(|p| matches!(p, Component::Normal(_) | Component::CurDir))
            && name.file_name().is_some(),
        "归档条目越出安装目录或名称无效"
    );
    Ok(name)
}
fn copy(path: &Path, src: impl Read, remaining: &mut u64, executable: bool) -> Result<()> {
    fs::create_dir_all(path.parent().unwrap())?;
    let mut out = File::create_new(path)?;
    let size = io::copy(&mut src.take(*remaining + 1), &mut out)?;
    ensure!(size <= *remaining, "JDK 解压超过 4 GiB，已中止");
    *remaining -= size;
    #[cfg(unix)]
    if executable {
        use std::os::unix::fs::PermissionsExt;
        out.set_permissions(fs::Permissions::from_mode(0o755))?;
    }
    #[cfg(not(unix))]
    let _ = executable;
    Ok(())
}
pub fn extract(file: &Path, dir: &Path, windows: bool) -> Result<PathBuf> {
    extract_with(file, dir, windows, |target, path| {
        #[cfg(unix)]
        std::os::unix::fs::symlink(target, path)?;
        #[cfg(not(unix))]
        {
            let _ = (target, path);
            bail!("不支持此平台的符号链接");
        }
        #[cfg(unix)]
        Ok(())
    })
}

fn extract_with(
    file: &Path,
    dir: &Path,
    windows: bool,
    link: impl Fn(&Path, &Path) -> Result<()>,
) -> Result<PathBuf> {
    fs::create_dir(dir)?;
    let f = File::open(file)?;
    let mut remaining = 4u64 << 30;
    if windows {
        let mut zip = zip::ZipArchive::new(f).map_err(|_| anyhow::anyhow!("JDK ZIP 格式损坏"))?;
        ensure!(zip.len() <= 100000, "JDK 条目过多");
        zip.validate_header_consistency()
            .context("JDK ZIP 文件头与目录不一致")?;
        for n in 0..zip.len() {
            let mut e = zip.by_index(n)?;
            let path = dir.join(member(Path::new(e.name()?.as_ref()))?);
            ensure!(
                !e.encrypted()
                    && !e.is_symlink()
                    && matches!(
                        e.unix_mode().unwrap_or(0) & 0o170000,
                        0 | 0o040000 | 0o100000
                    ),
                "Windows JDK 不接受加密条目、特殊文件或符号链接"
            );
            if e.is_dir() {
                fs::create_dir_all(path)?
            } else {
                copy(&path, &mut e, &mut remaining, false)?
            }
        }
    } else {
        let mut tar = tar::Archive::new(GzDecoder::new(f));
        let mut links = Vec::new();
        for (n, e) in tar.entries()?.enumerate() {
            ensure!(n < 100000, "JDK 条目过多");
            let mut e = e?;
            let path = dir.join(member(&e.path()?)?);
            let kind = e.header().entry_type();
            if kind.is_dir() {
                fs::create_dir_all(path)?
            } else if kind.is_file() {
                let executable = e.header().mode()? & 0o111 != 0;
                copy(&path, &mut e, &mut remaining, executable)?
            } else if kind.is_symlink() {
                let target = e.link_name()?.context("JDK 链接缺少目标")?.into_owned();
                ensure!(target.is_relative(), "JDK 链接不能指向绝对路径");
                // OpenJDK 的部分 legal 子目录只有链接、没有目录条目。须在创建任何链接前补齐，
                // 否则解析 ../java.base 时会因起点目录不存在而失败。
                fs::create_dir_all(path.parent().unwrap())?;
                links.push((path, target));
            } else {
                bail!("JDK 归档包含特殊设备或硬链接，未安装")
            }
        }
        // TAR 尾部只允许有限的零填充；读到 GZip 终点以核对 CRC。
        let mut tail = tar.into_inner().take(1024 * 1024);
        let mut buf = [0u8; 8192];
        loop {
            let n = tail.read(&mut buf)?;
            ensure!(
                tail.limit() != 0 && buf[..n].iter().all(|b| *b == 0),
                "JDK TAR 结束后有异常数据"
            );
            if n == 0 {
                break;
            }
        }
        // 所有普通文件和目录落盘后才建链接，目标必须已存在且仍位于同一 JDK 顶层目录。
        let root = dir.canonicalize()?;
        for (path, target) in links {
            let mut components = path
                .strip_prefix(dir)?
                .components()
                .filter(|p| matches!(p, Component::Normal(_)));
            let top = components.next().context("链接缺少根目录")?;
            let mut depth = components
                .count()
                .checked_sub(1)
                .context("链接必须位于 JDK 内")?;
            for part in target.components() {
                match part {
                    Component::Normal(_) => depth += 1,
                    Component::CurDir => (),
                    Component::ParentDir if depth > 0 => depth -= 1,
                    _ => bail!("链接越出 JDK 目录，发布后可能指向宿主文件"),
                }
            }
            let dest = path.parent().unwrap().join(&target).canonicalize()?;
            ensure!(
                dest.starts_with(root.join(top)) && (dest.is_file() || dest.is_dir()),
                "JDK 链接越出本次安装目录"
            );
            link(&target, &path)?;
        }
    }
    let mut entries = fs::read_dir(dir)?;
    let home = entries.next().context("JDK 包为空")??;
    ensure!(
        entries.next().is_none() && home.file_type()?.is_dir(),
        "JDK 包缺少唯一的主目录"
    );
    Ok(home.path())
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn openjdk_legal_link_only_directory_and_unsafe_targets() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let file = tmp.path().join("jdk.tar.gz");
        let name = "jdk-25/legal/java.compiler/LICENSE";
        for (i, target) in [
            "../java.base/LICENSE",
            "../../../jdk-25/legal/java.base/LICENSE",
            "../java.base/missing",
            "/etc/passwd",
        ]
        .into_iter()
        .enumerate()
        {
            let gzip = flate2::write::GzEncoder::new(File::create(&file)?, Default::default());
            let mut tar = tar::Builder::new(gzip);
            let mut header = tar::Header::new_gnu();
            header.set_size(0);
            header.set_mode(0o777);
            header.set_entry_type(tar::EntryType::Symlink);
            tar.append_link(&mut header, name, target)?;
            let mut header = tar::Header::new_gnu();
            header.set_size(1);
            header.set_mode(0o644);
            tar.append_data(&mut header, "jdk-25/legal/java.base/LICENSE", &b"x"[..])?;
            tar.into_inner()?.finish()?;
            let out = tmp.path().join(i.to_string());
            #[cfg(unix)]
            let result = extract(&file, &out, false);
            #[cfg(not(unix))]
            let result = extract_with(&file, &out, false, |target, path| {
                // Windows 无需符号链接特权，仍走实际 TAR 和目标核对。
                assert!(path.parent().unwrap().is_dir());
                fs::copy(path.parent().unwrap().join(target), path)?;
                Ok(())
            });
            if i == 0 {
                let home = result?;
                let published = tmp.path().join("published");
                fs::rename(home, &published)?;
                assert_eq!(
                    fs::read(published.join("legal/java.compiler/LICENSE"))?,
                    b"x"
                );
            } else {
                assert!(result.is_err());
                assert!(out.join(name).symlink_metadata().is_err());
            }
        }
        Ok(())
    }

    #[test]
    fn tar_gzip_and_zip_traversal() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let file = tmp.path().join("jdk.tar.gz");
        let gzip = flate2::write::GzEncoder::new(File::create(&file)?, Default::default());
        let mut tar = tar::Builder::new(gzip);
        let mut header = tar::Header::new_gnu();
        header.set_size(1);
        header.set_mode(0o755);
        header.set_cksum();
        tar.append_data(&mut header, "jdk/bin/java", &b"x"[..])?;
        tar.into_inner()?.finish()?;
        assert!(
            extract(&file, &tmp.path().join("linux"), false)?
                .join("bin/java")
                .is_file()
        );
        let bad = tmp.path().join("bad.zip");
        let mut zip = zip::ZipWriter::new(File::create(&bad)?);
        zip.start_file("../escaped", zip::write::SimpleFileOptions::default())?;
        zip.finish()?;
        assert!(extract(&bad, &tmp.path().join("windows"), true).is_err());
        assert!(!tmp.path().join("escaped").exists());
        Ok(())
    }
    #[test]
    fn directory_symlink_inside_jdk_is_allowed_but_escape_is_rejected() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let file = tmp.path().join("jdk.tar.gz");
        let gzip = flate2::write::GzEncoder::new(File::create(&file)?, Default::default());
        let mut tar = tar::Builder::new(gzip);
        let mut header = tar::Header::new_gnu();
        header.set_size(1);
        header.set_mode(0o644);
        tar.append_data(&mut header, "jdk-11/man/ja_JP.UTF-8/README", &b"x"[..])?;
        let mut header = tar::Header::new_gnu();
        header.set_size(0);
        header.set_mode(0o777);
        header.set_entry_type(tar::EntryType::Symlink);
        tar.append_link(&mut header, "jdk-11/man/ja", "ja_JP.UTF-8")?;
        tar.into_inner()?.finish()?;
        let out = tmp.path().join("out");
        #[cfg(unix)]
        let home = extract(&file, &out, false)?;
        #[cfg(not(unix))]
        let home = extract_with(&file, &out, false, |target, path| {
            fs::create_dir(path)?;
            fs::copy(
                path.parent().unwrap().join(target).join("README"),
                path.join("README"),
            )?;
            Ok(())
        })?;
        assert!(home.join("man/ja").is_dir());
        assert_eq!(fs::read(home.join("man/ja/README"))?, b"x");

        let outside = tmp.path().join("outside");
        fs::create_dir(&outside)?;
        let escape = tmp.path().join("escape.tar.gz");
        let gzip = flate2::write::GzEncoder::new(File::create(&escape)?, Default::default());
        let mut tar = tar::Builder::new(gzip);
        let mut header = tar::Header::new_gnu();
        header.set_size(0);
        header.set_mode(0o777);
        header.set_entry_type(tar::EntryType::Symlink);
        tar.append_link(&mut header, "jdk-11/escape", "../../outside")?;
        tar.into_inner()?.finish()?;
        let failed = tmp.path().join("failed");
        assert!(extract(&escape, &failed, false).is_err());
        assert!(failed.join("jdk-11/escape").symlink_metadata().is_err());
        Ok(())
    }
    #[test]
    fn confined_paths_and_normal_archive() -> Result<()> {
        for bad in [
            "../jdk",
            "jdk/../../java",
            "/java",
            "C:/java",
            "jdk\\..\\java",
        ] {
            assert!(member(Path::new(bad)).is_err())
        }
        let tmp = tempfile::tempdir()?;
        let file = tmp.path().join("test.zip");
        let mut zip = zip::ZipWriter::new(File::create(&file)?);
        zip.start_file(
            "jdk 21/bin/java.exe",
            zip::write::SimpleFileOptions::default(),
        )?;
        zip.finish()?;
        assert!(
            extract(&file, &tmp.path().join("out"), true)?
                .join("bin/java.exe")
                .is_file()
        );
        Ok(())
    }
}
