use super::marker::ActivationMarker;
use anyhow::{Context, Result, bail, ensure};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File, Metadata, OpenOptions},
    io::{self, Read, Write},
    path::{Path, PathBuf},
};
use uuid::Uuid;

const MANAGED_MARKER: &[u8] = b"gsm-owner-v1\n";
const ACTIVATION_LOCK: &str = "process-native.activation.lock";
const DEV_INTENT: &str = "activate.dev";

pub(super) fn activation_lock(state: &Path) -> Result<File> {
    let path = state.join(ACTIVATION_LOCK);
    let file = match create_file(&path, 0o600) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            ensure!(regular_artifact(&path)?, "原生进程 激活锁不是普通文件");
            OpenOptions::new().read(true).write(true).open(path)?
        }
        Err(error) => return Err(error).context("无法创建 原生进程 激活锁"),
    };
    ensure!(regular(&file.metadata()?), "原生进程 激活锁不是普通文件");
    Ok(file)
}

pub(super) fn mark_managed(state: &Path) -> Result<()> {
    let directory = state.join("plugin-owners");
    private_directory(&directory)?;
    let path = directory.join(crate::PLUGIN_ID);
    if !regular_artifact(&path)? {
        atomic_bytes(&directory, &path, MANAGED_MARKER)?;
    }
    ensure!(
        read_marker(&path)? == MANAGED_MARKER,
        "原生进程 插件所有者标记内容不正确"
    );
    Ok(())
}

pub(super) fn activation_pending(directory: &Path) -> Result<bool> {
    for name in ["activate.marker", "activate", DEV_INTENT] {
        if regular_artifact(&directory.join(name))? {
            return Ok(true);
        }
    }
    Ok(false)
}

pub(super) fn finish_untriggered_systemd_marker(directory: &Path, node_id: Uuid) -> Result<()> {
    let metadata = directory.join("activate.marker");
    let activation = directory.join("activate");
    if regular_artifact(&activation)?
        || regular_artifact(&directory.join(DEV_INTENT))?
        || !regular_artifact(&metadata)?
    {
        return Ok(());
    }
    // 调用方持激活锁并且已证实没有所有者；只有元数据而无触发表示发布停在两步之间。
    let mut bytes = Vec::new();
    File::open(&metadata)?.take(4097).read_to_end(&mut bytes)?;
    ensure!(bytes.len() <= 4096, "待发布的 原生进程 激活元数据过大");
    let marker: ActivationMarker =
        serde_json::from_slice(&bytes).context("待发布的 原生进程 激活元数据损坏")?;
    ensure!(
        marker.protocol == crate::PROTOCOL_VERSION
            && marker.node_id == node_id
            && !marker.request_id.is_nil()
            && marker.binary_sha256.len() == 64
            && marker
                .binary_sha256
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)),
        "待发布的 原生进程 激活元数据身份或摘要无效"
    );
    let versions = directory.join("versions");
    let version = versions.join(&marker.binary_sha256);
    ensure!(
        existing_directory(&versions)? && existing_directory(&version)?,
        "待发布的 Runner 副本目录缺失"
    );
    let binary = version.join(binary_name());
    ensure!(
        regular_artifact(&binary)?
            && hash_copy(&mut File::open(&binary)?, &mut io::sink())? == marker.binary_sha256,
        "待发布的 Runner 副本摘要不匹配"
    );
    fs::hard_link(binary, activation).context("完成未触发的 原生进程 systemd 激活失败")?;
    sync_directory(directory)
}

#[derive(serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct DevIntent {
    node_id: Uuid,
    request_id: Uuid,
}

pub(super) fn dev_intent(directory: &Path, node: Uuid) -> Result<Option<Uuid>> {
    let path = directory.join(DEV_INTENT);
    if !regular_artifact(&path)? {
        return Ok(None);
    }
    let mut bytes = Vec::new();
    File::open(path)?.take(4097).read_to_end(&mut bytes)?;
    ensure!(bytes.len() <= 4096, "开发激活请求过大");
    let intent: DevIntent = serde_json::from_slice(&bytes)?;
    ensure!(
        intent.node_id == node && !intent.request_id.is_nil(),
        "开发激活请求身份不匹配"
    );
    Ok(Some(intent.request_id))
}

pub(super) fn publish_dev_intent(directory: &Path, node_id: Uuid) -> Result<Uuid> {
    let request_id = Uuid::new_v4();
    let bytes = serde_json::to_vec(&DevIntent {
        node_id,
        request_id,
    })?;
    atomic_bytes(directory, &directory.join(DEV_INTENT), &bytes)?;
    Ok(request_id)
}

pub(super) fn systemd_pending(directory: &Path) -> Result<bool> {
    Ok(regular_artifact(&directory.join("activate.marker"))?
        | regular_artifact(&directory.join("activate"))?)
}

pub(super) fn clear_dev_intent(directory: &Path) -> Result<()> {
    let path = directory.join(DEV_INTENT);
    if regular_artifact(&path)? {
        fs::remove_file(path).context("清理已确认的开发启动标记失败")?;
        sync_directory(directory)?;
    }
    Ok(())
}

pub(super) fn publish_activation(
    directory: &Path,
    binary: &Path,
    marker: &ActivationMarker,
) -> Result<()> {
    let metadata = directory.join("activate.marker");
    let activation = directory.join("activate");
    atomic_bytes(directory, &metadata, &serde_json::to_vec(marker)?)
        .context("发布 原生进程 激活元数据失败")?;
    // systemd 只监听 activate；其出现之前元数据必须完整可见。
    if let Err(error) = fs::hard_link(binary, &activation) {
        // 唯一发布者持锁；已有触发意味着激活状态不明，不动现有文件。
        if error.kind() != io::ErrorKind::AlreadyExists && !regular_artifact(&activation)? {
            fs::remove_file(&metadata).context("清理未触发的激活元数据失败")?;
            sync_directory(directory)?;
        }
        return Err(error).context("发布 原生进程 systemd 激活硬链接失败");
    }
    sync_directory(directory)
}

pub(super) fn version_copy(source: &Path, directory: &Path) -> Result<(PathBuf, String)> {
    ensure!(
        regular_artifact(source)?,
        "已校验的插件入口不是普通可执行文件"
    );
    let mut executable = File::open(source).context("无法读取已校验的插件入口")?;
    ensure!(
        regular(&executable.metadata()?),
        "已校验的插件入口不是普通文件"
    );
    let versions = directory.join("versions");
    private_directory(&versions)?;
    let temp = TempFile::new(&versions, 0o700)?;
    let mut written = temp.file;
    let digest = hash_copy(&mut executable, &mut written)?;
    written.sync_all().context("同步 Runner 副本数据失败")?;
    drop(written);
    let version = versions.join(&digest);
    private_directory(&version)?;
    let destination = version.join(binary_name());
    match fs::hard_link(&temp.name.0, &destination) {
        Ok(()) => {
            sync_directory(&version)?;
            sync_directory(&versions)?;
        }
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error).context("发布 Runner 分版本文件失败"),
    }
    ensure!(
        regular_artifact(&destination)?,
        "Runner 分版本副本不是普通文件"
    );
    let actual = hash_copy(&mut File::open(&destination)?, &mut io::sink())?;
    ensure!(
        actual == digest,
        "已存在的 Runner 分版本副本内容不匹配；不会覆盖"
    );
    Ok((destination, digest))
}

fn binary_name() -> &'static str {
    if cfg!(windows) {
        "gsm-plugin-process-native.exe"
    } else {
        "gsm-plugin-process-native"
    }
}

fn hash_copy(reader: &mut impl Read, writer: &mut impl Write) -> Result<String> {
    let mut digest = Sha256::new();
    let mut buffer = [0; 64 * 1024];
    loop {
        let count = reader.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        digest.update(&buffer[..count]);
        writer.write_all(&buffer[..count])?;
    }
    Ok(hex::encode(digest.finalize()))
}

fn read_marker(path: &Path) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    File::open(path)?.take(64).read_to_end(&mut bytes)?;
    Ok(bytes)
}

fn atomic_bytes(directory: &Path, destination: &Path, bytes: &[u8]) -> Result<()> {
    let temp = TempFile::new(directory, 0o600)?;
    let mut file = temp.file;
    file.write_all(bytes)?;
    file.sync_all()?;
    drop(file);
    fs::hard_link(&temp.name.0, destination)
        .with_context(|| format!("不能覆盖或发布 {}", destination.display()))?;
    sync_directory(directory)
}

struct DropFile(PathBuf);
impl Drop for DropFile {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

struct TempFile {
    file: File,
    name: DropFile,
}
impl TempFile {
    fn new(directory: &Path, mode: u32) -> Result<Self> {
        let name = directory.join(format!(".pending-{}", Uuid::new_v4()));
        let file = create_file(&name, mode).context("创建 原生进程 私有临时文件失败")?;
        Ok(Self {
            file,
            name: DropFile(name),
        })
    }
}

fn create_file(path: &Path, mode: u32) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.create_new(true).read(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(mode);
    }
    #[cfg(not(unix))]
    let _ = mode;
    options.open(path)
}

pub(super) fn existing_directory(path: &Path) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => {
            ensure!(
                metadata.is_dir() && !link_like(&metadata),
                "原生进程 私有目录不是普通目录：{}",
                path.display()
            );
            #[cfg(unix)]
            {
                use std::os::unix::fs::{MetadataExt, PermissionsExt};
                // 应继承节点账户的私有空间，不修复指向陌生用户数据的目录。
                ensure!(
                    metadata.permissions().mode() & 0o077 == 0
                        && metadata.uid() == unsafe { libc::geteuid() },
                    "原生进程 私有目录属主或权限错误：{}",
                    path.display()
                );
            }
            Ok(true)
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => {
            Err(error).with_context(|| format!("检查 原生进程 私有目录失败：{}", path.display()))
        }
    }
}

pub(crate) fn private_directory(path: &Path) -> Result<()> {
    if !existing_directory(path)? {
        #[cfg(unix)]
        let create = {
            use std::os::unix::fs::DirBuilderExt;
            fs::DirBuilder::new().mode(0o700).create(path)
        };
        #[cfg(not(unix))]
        let create = fs::create_dir(path);
        match create {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("创建 原生进程 私有目录失败：{}", path.display()));
            }
        }
        ensure!(
            existing_directory(path)?,
            "创建后的 原生进程 私有目录不可用"
        );
    }
    Ok(())
}

pub(super) fn remove_retired(directory: &Path) -> Result<()> {
    // 保留干净退役证明直到映像及其余副本可删；Windows 映像被占用时可安全重试。
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        if entry.file_name() == "owner.json" || entry.file_name() == "runner.lock" {
            continue;
        }
        let metadata = fs::symlink_metadata(entry.path())?;
        ensure!(
            !link_like(&metadata),
            "原生进程 退役目录含有链接，不递归清理：{}",
            entry.path().display()
        );
        if metadata.is_dir() {
            fs::remove_dir_all(entry.path())?;
        } else {
            fs::remove_file(entry.path())?;
        }
    }
    fs::remove_dir_all(directory)?;
    Ok(())
}

fn regular_artifact(path: &Path) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if regular(&metadata) => Ok(true),
        Ok(_) => bail!("拒绝 原生进程 文件链接或非普通载荷：{}", path.display()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => {
            Err(error).with_context(|| format!("检查 原生进程 文件失败：{}", path.display()))
        }
    }
}

fn regular(metadata: &Metadata) -> bool {
    metadata.is_file() && !link_like(metadata)
}

fn link_like(metadata: &Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
    }
    #[cfg(not(windows))]
    {
        metadata.file_type().is_symlink()
    }
}

fn sync_directory(directory: &Path) -> Result<()> {
    #[cfg(unix)]
    File::open(directory)?
        .sync_all()
        .context("同步 原生进程 状态目录失败")?;
    #[cfg(not(unix))]
    let _ = directory;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verified_copy_refuses_to_replace_existing_version() {
        let scratch = std::env::temp_dir().join(format!("gsm-pty-worker-test-{}", Uuid::new_v4()));
        private_directory(&scratch).unwrap();
        struct Cleanup(PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        let _cleanup = Cleanup(scratch.clone());
        let source = scratch.join("source.exe");
        fs::write(&source, b"first").unwrap();
        let (copy, original) = version_copy(&source, &scratch).unwrap();
        assert_eq!(fs::read(&copy).unwrap(), b"first");
        assert_eq!(
            version_copy(&source, &scratch).unwrap(),
            (copy.clone(), original)
        );
        fs::write(&copy, b"not-the-original").unwrap();
        assert!(version_copy(&source, &scratch).is_err());
        assert_eq!(fs::read(&copy).unwrap(), b"not-the-original");
        fs::write(&source, b"new version").unwrap();
        assert_ne!(version_copy(&source, &scratch).unwrap().0, copy);
    }
}
