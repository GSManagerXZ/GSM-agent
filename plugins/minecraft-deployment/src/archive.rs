use anyhow::{Context, Result};
use std::{
    fs::File,
    io::{self, Read, Write},
    path::{Path, PathBuf},
};

const MAX_ENTRIES: usize = 200_000;
const MAX_BYTES: u64 = 4 * 1024 * 1024 * 1024;

#[derive(Clone, Copy)]
pub(crate) enum Kind {
    Zip,
    TarGz,
}

#[derive(Debug)]
pub(crate) struct UnsafeEntry;

impl std::fmt::Display for UnsafeEntry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("归档包含越界、冲突或不支持的条目")
    }
}
impl std::error::Error for UnsafeEntry {}

pub(crate) fn extraction_error(cause: anyhow::Error) -> &'static str {
    if cause.is::<UnsafeEntry>() {
        "[MC_JAVA_ARCHIVE_UNSAFE] Java 运行时归档包含不安全的路径、链接或条目；未发布，核对来源后重试"
    } else {
        "[MC_JAVA_ARCHIVE_FAILED] 无法读取或解包 Java 运行时归档；未发布，请检查归档、目录权限和剩余空间后重试"
    }
}

pub(crate) fn extract(archive: &Path, kind: Kind, destination: &Path) -> Result<()> {
    std::fs::create_dir(destination).context("创建私有解压目录失败")?;
    match kind {
        Kind::Zip => extract_zip(archive, destination),
        Kind::TarGz => extract_tar(archive, destination, tar_symlink),
    }
}

#[cfg(unix)]
fn tar_symlink(target: &Path, path: &Path) -> Result<()> {
    Ok(std::os::unix::fs::symlink(target, path)?)
}

#[cfg(not(unix))]
fn tar_symlink(_target: &Path, _path: &Path) -> Result<()> {
    Err(UnsafeEntry.into())
}

fn extract_zip(archive: &Path, destination: &Path) -> Result<()> {
    let file =
        File::open(archive).with_context(|| format!("打开归档 {} 失败", archive.display()))?;
    let mut zip = zip::ZipArchive::new(file).context("归档不是有效的 ZIP")?;
    if zip.len() > MAX_ENTRIES {
        return Err(UnsafeEntry.into());
    }
    zip.validate_header_consistency()
        .context("ZIP 文件头与目录不一致")?;
    let mut remaining = MAX_BYTES;
    for index in 0..zip.len() {
        let mut entry = zip.by_index(index).context("读取 ZIP 条目失败")?;
        let name = entry.name().context("读取 ZIP 条目名称失败")?;
        let mode = entry.unix_mode().unwrap_or(0);
        if entry.encrypted()
            || entry.is_symlink()
            || !matches!(mode & 0o170000, 0 | 0o040000 | 0o100000)
        {
            return Err(UnsafeEntry.into());
        }
        let relative = safe_relative(&name, entry.is_dir())?;
        let target = destination.join(relative);
        if entry.is_dir() {
            create_directory(&target)?;
        } else {
            // 仅采信普通文件的执行标记，沿用 TAR 的固定权限，不照搬归档权限。
            let executable = mode & 0o170000 == 0o100000 && mode & 0o111 != 0;
            copy(&target, &mut entry, &mut remaining, executable)?;
        }
    }
    Ok(())
}

fn extract_tar(
    archive: &Path,
    destination: &Path,
    link: impl Fn(&Path, &Path) -> Result<()>,
) -> Result<()> {
    let decoder = flate2::read::GzDecoder::new(File::open(archive)?);
    let mut tar = tar::Archive::new(decoder);
    let mut remaining = MAX_BYTES;
    let mut links = Vec::new();
    let mut files = std::collections::HashSet::new();
    for (index, entry) in tar.entries()?.enumerate() {
        if index >= MAX_ENTRIES {
            return Err(UnsafeEntry.into());
        }
        let mut entry = entry?;
        let kind = entry.header().entry_type();
        let path = entry.path()?;
        let relative = safe_relative(path.to_str().ok_or(UnsafeEntry)?, kind.is_dir())?;
        let path = destination.join(&relative);
        if kind.is_dir() {
            create_directory(&path)?;
        } else if kind.is_file() {
            let executable = entry.header().mode()? & 0o111 != 0;
            copy(&path, &mut entry, &mut remaining, executable)?;
            files.insert(relative);
        } else if kind.is_symlink() {
            let target = entry.link_name()?.ok_or(UnsafeEntry)?.into_owned();
            create_directory(path.parent().unwrap())?;
            links.push((relative, path, target));
        } else {
            return Err(UnsafeEntry.into());
        }
    }
    // 与 JDK 解包相同：读到 GZip 终点校验 CRC，所有普通文件落盘后才核对并创建链接。
    let mut tail = tar.into_inner().take(1024 * 1024);
    let mut buffer = [0u8; 8192];
    loop {
        let read = tail.read(&mut buffer)?;
        if tail.limit() == 0 || buffer[..read].iter().any(|byte| *byte != 0) {
            return Err(UnsafeEntry.into());
        }
        if read == 0 {
            break;
        }
    }
    let mut unique = std::collections::HashSet::new();
    for (relative, path, target) in &links {
        let mut resolved = relative.parent().ok_or(UnsafeEntry)?.to_owned();
        if resolved.as_os_str().is_empty()
            || std::fs::symlink_metadata(path).is_ok()
            || !unique.insert(relative)
        {
            return Err(UnsafeEntry.into());
        }
        // 不接受可能携带宿主语义的目标，也不接受通过另一个链接间接查找。
        let target_name = target.to_str().ok_or(UnsafeEntry)?;
        if target_name.len() > 4096
            || target_name.contains(['\\', ':', '\0'])
            || target_name.is_empty()
        {
            return Err(UnsafeEntry.into());
        }
        for part in target.components() {
            match part {
                std::path::Component::Normal(value) => {
                    if !destination.join(&resolved).is_dir() {
                        return Err(UnsafeEntry.into());
                    }
                    resolved.push(value);
                }
                std::path::Component::CurDir => (),
                std::path::Component::ParentDir
                    if resolved.components().count() > 1
                        && destination.join(&resolved).is_dir() =>
                {
                    resolved.pop();
                }
                _ => return Err(UnsafeEntry.into()),
            }
        }
        if !files.contains(&resolved)
            || !std::fs::symlink_metadata(path.parent().unwrap().join(target))
                .is_ok_and(|meta| meta.is_file())
        {
            return Err(UnsafeEntry.into());
        }
    }
    for (_, path, target) in links {
        link(&target, &path)?;
    }
    Ok(())
}

fn copy(path: &Path, entry: impl Read, remaining: &mut u64, executable: bool) -> Result<()> {
    create_directory(path.parent().unwrap())?;
    let mut output = File::create_new(path).map_err(conflict)?;
    let written = io::copy(&mut entry.take(*remaining + 1), &mut output)?;
    if written > *remaining {
        return Err(UnsafeEntry.into());
    }
    *remaining -= written;
    output.flush()?;
    #[cfg(unix)]
    if executable {
        use std::os::unix::fs::PermissionsExt;
        output.set_permissions(std::fs::Permissions::from_mode(0o755))?;
    }
    #[cfg(not(unix))]
    let _ = executable;
    Ok(())
}

fn create_directory(path: &Path) -> Result<()> {
    std::fs::create_dir_all(path).map_err(conflict)?;
    Ok(())
}

fn conflict(cause: io::Error) -> anyhow::Error {
    if matches!(
        cause.kind(),
        io::ErrorKind::AlreadyExists | io::ErrorKind::NotADirectory
    ) {
        UnsafeEntry.into()
    } else {
        cause.into()
    }
}

fn safe_relative(name: &str, directory: bool) -> Result<PathBuf> {
    let bad = || anyhow::Error::new(UnsafeEntry);
    if name.len() > 4096 || name.contains(['\\', ':', '\0']) {
        return Err(bad());
    }
    let mut name = name;
    while let Some(rest) = name.strip_prefix("./") {
        name = rest;
    }
    if directory && let Some(rest) = name.strip_suffix('/') {
        name = rest;
    }
    if name.is_empty() || name.len() > 4096 {
        return Err(bad());
    }
    let mut relative = PathBuf::new();
    for part in name.split('/') {
        if part.is_empty() || part == "." || part == ".." || part.len() > 255 {
            return Err(bad());
        }
        #[cfg(windows)]
        {
            let stem = part
                .split('.')
                .next()
                .unwrap()
                .trim_end()
                .to_ascii_uppercase();
            if part.ends_with(['.', ' '])
                || part.contains(['<', '>', '"', '|', '?', '*'])
                || matches!(
                    stem.as_str(),
                    "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
                )
                || stem
                    .strip_prefix("COM")
                    .or_else(|| stem.strip_prefix("LPT"))
                    .is_some_and(|n| {
                        matches!(
                            n,
                            "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
                        )
                    })
            {
                return Err(bad());
            }
        }
        relative.push(part);
    }
    Ok(relative)
}

/// 镜像或官方来源提供的 JAR 用途；识别不了时不猜测，交给调用方回退。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum JarKind {
    ForgeInstaller,
    FabricInstaller,
    FabricLauncher,
    ForgeServer,
    Unknown,
}

pub(crate) fn jar_kind_label(kind: JarKind) -> &'static str {
    match kind {
        JarKind::ForgeInstaller => "Forge 安装器",
        JarKind::FabricInstaller => "Fabric 安装器",
        JarKind::FabricLauncher => "Fabric 启动核心",
        JarKind::ForgeServer => "Forge 服务端核心",
        JarKind::Unknown => "无法识别的 JAR",
    }
}

/// 读取 JAR 清单与安装器特征，只用于判断用途，不执行任何内容。
pub(crate) fn inspect_jar(path: &Path) -> Result<JarKind> {
    let file = File::open(path).with_context(|| format!("打开 {} 失败", path.display()))?;
    let mut zip = zip::ZipArchive::new(file).context("文件不是有效的 JAR/ZIP")?;
    let installer = zip.by_name("install_profile.json").is_ok();
    let mut manifest = String::new();
    if let Ok(entry) = zip.by_name("META-INF/MANIFEST.MF") {
        entry
            .take(64 * 1024)
            .read_to_string(&mut manifest)
            .context("读取 JAR 清单失败")?;
    }
    if installer {
        return Ok(JarKind::ForgeInstaller);
    }
    let main = main_class(&manifest).unwrap_or_default();
    if main.contains("FabricServerLauncher") {
        return Ok(JarKind::FabricLauncher);
    }
    if main.contains("net.fabricmc.installer") {
        return Ok(JarKind::FabricInstaller);
    }
    if main.contains("bootstraplauncher") || main.contains("ServerMain") {
        return Ok(JarKind::ForgeServer);
    }
    Ok(JarKind::Unknown)
}

fn main_class(manifest: &str) -> Option<String> {
    let mut joined = String::new();
    for line in manifest.lines() {
        if let Some(rest) = line.strip_prefix(' ') {
            joined.push_str(rest);
        } else if line.contains(':') {
            joined.push('\n');
            joined.push_str(line);
        }
    }
    joined.lines().find_map(|line| {
        line.strip_prefix("Main-Class:")
            .map(|value| value.trim().to_owned())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn entry_paths_reject_escape_and_absolute_forms() {
        for name in [
            "../x",
            "/etc/passwd",
            "a/../../b",
            "C:/windows",
            "a\\b",
            "a\0b",
            "",
            "./",
        ] {
            assert!(safe_relative(name, false).is_err(), "{name:?}");
        }
        assert_eq!(
            safe_relative("./jdk-21/bin/java", false).unwrap(),
            PathBuf::from("jdk-21/bin/java")
        );
        assert_eq!(
            safe_relative("jdk-21/", true).unwrap(),
            PathBuf::from("jdk-21")
        );
    }

    #[test]
    fn temurin_tar_internal_links_and_unsafe_siblings() -> Result<()> {
        use tar::{Builder, EntryType, Header};
        let temp = tempfile::tempdir()?;
        let archive = temp.path().join("runtime.tar.gz");
        for (index, (name, link_target, kind)) in [
            (
                "java/legal/java.compiler/LICENSE",
                "../java.base/LICENSE",
                EntryType::Symlink,
            ),
            (
                "java/legal/java.compiler/LICENSE",
                "../../../java/legal/java.base/LICENSE",
                EntryType::Symlink,
            ),
            (
                "java/legal/java.compiler/LICENSE",
                "../other/LICENSE",
                EntryType::Symlink,
            ),
            (
                "java/legal/java.compiler/LICENSE",
                "/expected",
                EntryType::Symlink,
            ),
            (
                "java/legal/java.compiler/LICENSE",
                "java/legal/java.base/LICENSE",
                EntryType::Link,
            ),
            ("java/legal/java.base", "../LICENSE", EntryType::Symlink),
            (
                "java/legal/java.compiler/LICENSE",
                "../java.alias/LICENSE",
                EntryType::Symlink,
            ),
        ]
        .into_iter()
        .enumerate()
        {
            let zip = flate2::write::GzEncoder::new(File::create(&archive)?, Default::default());
            let mut tar = Builder::new(zip);
            let mut header = Header::new_gnu();
            header.set_size(0);
            header.set_mode(0o777);
            header.set_entry_type(kind);
            tar.append_link(&mut header, name, link_target)?;
            if index == 6 {
                let mut header = Header::new_gnu();
                header.set_size(0);
                header.set_mode(0o777);
                header.set_entry_type(EntryType::Symlink);
                tar.append_link(&mut header, "java/legal/java.alias", "java.base")?;
            }
            let mut header = Header::new_gnu();
            header.set_size(1);
            header.set_mode(0o644);
            tar.append_data(&mut header, "java/legal/java.base/LICENSE", &b"x"[..])?;
            tar.into_inner()?.finish()?;
            let out = temp.path().join(index.to_string());
            std::fs::create_dir(&out)?;
            let result = extract_tar(&archive, &out, |target, path| {
                #[cfg(unix)]
                std::os::unix::fs::symlink(target, path)?;
                #[cfg(not(unix))]
                std::fs::copy(path.parent().unwrap().join(target), path)?;
                Ok(())
            });
            if index == 0 {
                result?;
                let published = temp.path().join("published");
                std::fs::rename(out.join("java"), &published)?;
                assert_eq!(
                    std::fs::read(published.join("legal/java.compiler/LICENSE"))?,
                    b"x"
                );
            } else {
                assert!(result.unwrap_err().is::<UnsafeEntry>());
                assert!(!std::fs::symlink_metadata(out.join(name)).is_ok_and(|m| m.is_symlink()));
            }
        }
        let entry_error = extraction_error(UnsafeEntry.into());
        assert!(entry_error.starts_with("[MC_JAVA_ARCHIVE_UNSAFE] "));
        assert!(
            extraction_error(File::open(temp.path().join("missing")).unwrap_err().into())
                .starts_with("[MC_JAVA_ARCHIVE_FAILED] ")
        );
        Ok(())
    }

    #[test]
    fn zip_with_traversal_is_rejected_before_writing() {
        use std::io::Write;
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("bad.zip");
        let file = File::create(&path).unwrap();
        let mut writer = zip::ZipWriter::new(file);
        writer
            .start_file("../escape.txt", zip::write::SimpleFileOptions::default())
            .unwrap();
        writer.write_all(b"x").unwrap();
        writer.finish().unwrap();
        let destination = temp.path().join("out");
        assert!(extract(&path, Kind::Zip, &destination).is_err());
        assert!(!temp.path().join("escape.txt").exists());
    }
}
