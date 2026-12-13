use anyhow::{Context, Result, bail};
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

/// 只解压普通文件与目录；拒绝绝对路径、`..`、盘符、设备名和任何链接或特殊条目。
pub(crate) fn extract(archive: &Path, kind: Kind, destination: &Path) -> Result<()> {
    std::fs::create_dir_all(destination)
        .with_context(|| format!("创建解压目录 {} 失败", destination.display()))?;
    match kind {
        Kind::Zip => extract_zip(archive, destination),
        Kind::TarGz => extract_tar(archive, destination),
    }
}

fn extract_zip(archive: &Path, destination: &Path) -> Result<()> {
    let file =
        File::open(archive).with_context(|| format!("打开归档 {} 失败", archive.display()))?;
    let mut zip = zip::ZipArchive::new(file).context("归档不是有效的 ZIP")?;
    let mut count = 0usize;
    let mut total = 0u64;
    for index in 0..zip.len() {
        let mut entry = zip.by_index(index).context("读取 ZIP 条目失败")?;
        let name = entry.name().context("读取 ZIP 条目名称失败")?.to_string();
        if let Some(mode) = entry.unix_mode() {
            let kind = mode & 0o170000;
            if !matches!(kind, 0 | 0o040000 | 0o100000) {
                bail!("Java 运行时归档包含链接或特殊条目：{name:?}");
            }
        }
        let relative = safe_relative(&name, entry.is_dir())?;
        let target = destination.join(&relative);
        if entry.is_dir() {
            create_directory(&target)?;
            continue;
        }
        bounds(&mut count, &mut total, entry.size(), &name)?;
        if let Some(parent) = target.parent() {
            create_directory(parent)?;
        }
        let mut output =
            File::create(&target).with_context(|| format!("创建文件 {} 失败", target.display()))?;
        io::copy(&mut entry, &mut output)
            .with_context(|| format!("写入文件 {} 失败", target.display()))?;
        output.flush()?;
    }
    Ok(())
}

fn extract_tar(archive: &Path, destination: &Path) -> Result<()> {
    let file =
        File::open(archive).with_context(|| format!("打开归档 {} 失败", archive.display()))?;
    let decoder = flate2::read::GzDecoder::new(file);
    let mut tar = tar::Archive::new(decoder);
    let mut count = 0usize;
    let mut total = 0u64;
    for entry in tar.entries().context("读取 tar 条目失败")? {
        let mut entry = entry.context("读取 tar 条目失败")?;
        let kind = entry.header().entry_type();
        if kind.is_symlink() || kind.is_hard_link() {
            bail!("Java 运行时归档包含指向其他位置的链接条目");
        }
        if !kind.is_file() && !kind.is_dir() {
            bail!("Java 运行时归档包含不支持的特殊条目");
        }
        let path = entry.path().context("读取 tar 条目路径失败")?;
        let name = path.to_string_lossy().into_owned();
        drop(path);
        let relative = safe_relative(&name, kind.is_dir())?;
        let target = destination.join(&relative);
        if kind.is_dir() {
            create_directory(&target)?;
            continue;
        }
        bounds(&mut count, &mut total, entry.size(), &name)?;
        if let Some(parent) = target.parent() {
            create_directory(parent)?;
        }
        let mut output =
            File::create(&target).with_context(|| format!("创建文件 {} 失败", target.display()))?;
        io::copy(&mut entry, &mut output)
            .with_context(|| format!("写入文件 {} 失败", target.display()))?;
        output.flush()?;
    }
    Ok(())
}

fn bounds(count: &mut usize, total: &mut u64, size: u64, name: &str) -> Result<()> {
    *count += 1;
    if *count > MAX_ENTRIES {
        bail!("Java 运行时归档条目数量超过上限");
    }
    *total = total
        .checked_add(size)
        .context("Java 运行时归档解压体积溢出")?;
    if *total > MAX_BYTES {
        bail!("Java 运行时归档解压体积超过上限：{name:?}");
    }
    Ok(())
}

fn create_directory(path: &Path) -> Result<()> {
    match std::fs::create_dir(path) {
        Ok(()) => Ok(()),
        Err(cause) if cause.kind() == io::ErrorKind::AlreadyExists => {
            let meta = std::fs::symlink_metadata(path)
                .with_context(|| format!("检查目录 {} 失败", path.display()))?;
            if meta.is_dir() && !crate::paths::redirected(&meta) {
                Ok(())
            } else {
                bail!("解压目标 {} 已存在且不是普通目录", path.display());
            }
        }
        Err(cause) => Err(cause).with_context(|| format!("创建目录 {} 失败", path.display())),
    }
}

fn safe_relative(name: &str, directory: bool) -> Result<PathBuf> {
    let bad = || anyhow::anyhow!("归档条目路径无法安全解压：{name:?}");
    if name.len() > 4096 || name.contains(['\\', '\0']) {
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
        let bytes = part.as_bytes();
        if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
            return Err(bad());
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
