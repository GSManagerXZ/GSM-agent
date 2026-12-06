use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

#[cfg(target_os = "linux")]
mod worker_identity;
#[cfg(windows)]
mod worker_recovery;

pub use gsm_plugin_manifest::{Manifest, valid_identifier};

pub fn check_compatibility(
    manifest: &Manifest,
) -> std::result::Result<(), gsm_plugin_manifest::CompatibilityError> {
    manifest.compatibility(
        std::env::consts::OS,
        std::env::consts::ARCH,
        env!("CARGO_PKG_VERSION"),
        gsm_plugin_sdk::IPC_MAJOR,
    )
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Package {
    pub manifest: Manifest,
    pub digest: String,
    pub binary_sha256: String,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Installed {
    pub active: Package,
    pub previous: Option<Package>,
    #[serde(default = "enabled_by_default", skip_serializing_if = "is_enabled")]
    pub enabled: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub uninstall_pending: bool,
}

fn enabled_by_default() -> bool {
    true
}
fn is_enabled(value: &bool) -> bool {
    *value
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Snapshot {
    pub plugins: BTreeMap<String, Installed>,
}

#[derive(Clone)]
pub struct Store {
    state: PathBuf,
}

impl Store {
    pub fn new(state: &Path) -> Self {
        Self {
            state: state.to_owned(),
        }
    }

    pub fn state_directory(&self) -> &Path {
        &self.state
    }

    pub fn plugin_config_path(&self, id: &str) -> PathBuf {
        self.state
            .join("plugin-config")
            .join(format!("{}.json", hex::encode(Sha256::digest(id))))
    }

    pub fn load(&self) -> Result<Snapshot> {
        let path = self.state.join("active-plugins.json");
        match fs::symlink_metadata(&path) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Snapshot::default()),
            result => {
                result?;
                let snapshot = read_json(&path)?;
                self.validate(&snapshot, false)?;
                Ok(snapshot)
            }
        }
    }

    pub fn save(&self, snapshot: &Snapshot) -> Result<()> {
        self.validate(snapshot, false)?;
        write_json(&self.state.join("active-plugins.json"), snapshot)
    }

    pub fn validate(&self, snapshot: &Snapshot, check_payload: bool) -> Result<()> {
        for (id, installed) in &snapshot.plugins {
            ensure!(
                !installed.uninstall_pending || !installed.enabled,
                "pending uninstall cannot be enabled: {id}"
            );
            for package in std::iter::once(&installed.active).chain(installed.previous.iter()) {
                package.manifest.validate_metadata()?;
                ensure!(
                    *id == package.manifest.plugin_id
                        && is_digest(&package.digest)
                        && is_digest(&package.binary_sha256),
                    "invalid plugin snapshot entry"
                );
                ensure!(
                    package_digest(&package.manifest, &package.binary_sha256)? == package.digest,
                    "plugin snapshot digest mismatch"
                );
                if check_payload && !installed.uninstall_pending {
                    self.verify(package)?;
                }
            }
        }
        Ok(())
    }

    pub fn inspect(&self, source: &Path) -> Result<Manifest> {
        check_dir(source)?;
        let manifest: Manifest = read_json(&source.join("plugin.json"))?;
        manifest.validate_metadata()?;
        check_file(&source.join(&manifest.entry))?;
        Ok(manifest)
    }

    pub fn stage(&self, source: &Path) -> Result<Package> {
        let manifest = self.inspect(source)?;
        check_compatibility(&manifest)?;
        let source_binary = source.join(&manifest.entry);
        check_file(&source_binary)?;
        let bucket = self.bucket(&manifest.plugin_id);
        ensure_dir(&self.state.join("plugins"))?;
        ensure_dir(&bucket)?;
        let temp = tempfile::Builder::new()
            .prefix(".incoming-")
            .tempdir_in(&bucket)?;
        let binary = temp.path().join(worker_filename());
        fs::copy(&source_binary, &binary)
            .with_context(|| format!("copy plugin entry {}", source_binary.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&binary, fs::Permissions::from_mode(0o700))?;
        }
        File::options().write(true).open(&binary)?.sync_all()?;
        let binary_sha256 = sha256_file(&binary)?;
        let digest = package_digest(&manifest, &binary_sha256)?;
        let package = Package {
            manifest,
            digest,
            binary_sha256,
        };
        let target = bucket.join(&package.digest);
        if target.try_exists()? {
            self.verify(&package)?;
        } else {
            fs::rename(temp.path(), &target).context("publish version directory")?;
            sync_directory(&bucket)?;
        }
        Ok(package)
    }

    pub fn verify(&self, package: &Package) -> Result<PathBuf> {
        let bucket = self.bucket(&package.manifest.plugin_id);
        check_dir(&self.state.join("plugins"))?;
        check_dir(&bucket)?;
        let dir = bucket.join(&package.digest);
        check_dir(&dir)?;
        let binary = dir.join(worker_filename());
        let actual = sha256_file(&binary)?;
        ensure!(
            actual == package.binary_sha256,
            "installed payload checksum changed: {}",
            package.manifest.plugin_id
        );
        Ok(binary)
    }

    // 由 Agent 所有权锁和生命周期串行锁保护；跨重启禁止代次复用。
    pub fn next_generation(&self) -> Result<u64> {
        let path = self.state.join("worker-generation.json");
        let last: u64 = match fs::symlink_metadata(&path) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => 0,
            result => {
                result?;
                read_json(&path)?
            }
        };
        let next = last
            .checked_add(1)
            .context("Worker generation counter exhausted")?;
        write_json(&path, &next)?;
        Ok(next)
    }

    pub fn guard_worker(&self, id: &str, generation: u64) -> Result<WorkerGuard> {
        let bucket = self.bucket(id);
        check_dir(&bucket)?;
        let path = bucket.join(format!("worker-{generation}.running"));
        File::options()
            .write(true)
            .create_new(true)
            .open(&path)?
            .sync_all()?;
        sync_directory(&bucket)?;
        Ok(WorkerGuard(path))
    }

    pub fn clear_versions(&self, id: &str) -> Result<()> {
        let dir = self.bucket(id);
        if dir.try_exists()? {
            check_dir(&self.state.join("plugins"))?;
            check_dir(&dir)?;
            // 宿主异常退出后没有原子进程句柄，不能把一个可能仍活着的 Worker 当成已退出。
            for item in fs::read_dir(&dir)? {
                let item = item?;
                if let Some(number) = item
                    .file_name()
                    .to_str()
                    .and_then(|name| name.strip_prefix("worker-"))
                    .and_then(|name| name.strip_suffix(".running"))
                {
                    let recovery = if cfg!(windows) {
                        "请从管理菜单停止 Agent 后，再确认卸载此插件；这不会强停旧 Worker"
                    } else {
                        "请先停止 Agent，再重试卸载；不可核验的旧代次不会移除 Worker 载荷"
                    };
                    bail!("插件 {id} 的 Worker 代次 {number} 未确认退出；{recovery}");
                }
            }
            for item in fs::read_dir(&dir)? {
                let item = item?;
                if item.file_name().to_str().is_some_and(is_digest) {
                    check_dir(&item.path())?;
                    for file in fs::read_dir(item.path())? {
                        let file = file?;
                        ensure!(
                            file.file_name() == worker_filename(),
                            "unrecognized file in plugin version directory"
                        );
                        check_file(&file.path())?;
                        fs::remove_file(file.path())?;
                    }
                    fs::remove_dir(item.path())?;
                }
            }
            sync_directory(&dir)?;
            if fs::read_dir(&dir)?.next().is_none() {
                fs::remove_dir(dir)?;
                sync_directory(&self.state.join("plugins"))?;
            }
        }
        Ok(())
    }

    fn bucket(&self, id: &str) -> PathBuf {
        self.state
            .join("plugins")
            .join(hex::encode(Sha256::digest(id)))
    }
}

// 只有进程所有者确认没有子进程或已回收，才允许删除守卫；Drop 不作猜测。
pub struct WorkerGuard(PathBuf);

impl WorkerGuard {
    pub fn confirm_exit(self) -> Result<()> {
        fs::remove_file(&self.0)?;
        sync_directory(self.0.parent().expect("worker guard has a parent"))?;
        Ok(())
    }
}

pub fn package_digest(manifest: &Manifest, binary_sha: &str) -> Result<String> {
    let mut hash = Sha256::new();
    hash.update(serde_json::to_vec(manifest)?);
    hash.update(binary_sha);
    Ok(hex::encode(hash.finalize()))
}

fn worker_filename() -> &'static str {
    if cfg!(windows) {
        "worker.exe"
    } else {
        "worker"
    }
}

fn is_digest(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

pub fn sha256_file(path: &Path) -> Result<String> {
    check_file(path)?;
    let mut f = File::open(path)?;
    let mut sha = Sha256::new();
    std::io::copy(&mut f, &mut sha)?;
    Ok(hex::encode(sha.finalize()))
}

pub fn read_json<T: DeserializeOwned>(path: &Path) -> Result<T> {
    check_file(path)?;
    let mut bytes = Vec::new();
    File::open(path)?
        .take(8 * 1024 * 1024 + 1)
        .read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() <= 8 * 1024 * 1024,
        "JSON file exceeds maximum size"
    );
    serde_json::from_slice(&bytes).with_context(|| format!("decode {}", path.display()))
}

pub fn write_json(path: &Path, object: &impl Serialize) -> Result<()> {
    let dir = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let mut temp = tempfile::NamedTempFile::new_in(dir)?;
    serde_json::to_writer(temp.as_file_mut(), object)?;
    temp.write_all(b"\n")?;
    temp.as_file().sync_all()?;
    temp.persist(path)
        .with_context(|| format!("commit {}", path.display()))?;
    // 重命名已经对读者可见；目录刷新失败不能被当成旧记录仍然生效。
    let _ = sync_directory(dir);
    Ok(())
}

pub fn ensure_dir(path: &Path) -> Result<()> {
    match fs::create_dir(path) {
        Ok(()) => (),
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => (),
        Err(error) => return Err(error).with_context(|| format!("create {}", path.display())),
    }
    check_dir(path)
}

pub fn check_dir(path: &Path) -> Result<()> {
    check_kind(path, true)
}
pub fn check_file(path: &Path) -> Result<()> {
    check_kind(path, false)
}

fn check_kind(path: &Path, dir: bool) -> Result<()> {
    let meta = fs::symlink_metadata(path).with_context(|| format!("inspect {}", path.display()))?;
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const REPARSE_POINT: u32 = 0x400;
        if meta.file_attributes() & REPARSE_POINT != 0 {
            bail!("reparse point is not accepted: {}", path.display());
        }
    }
    if (dir && !meta.is_dir()) || (!dir && !meta.is_file()) {
        bail!("unexpected file type: {}", path.display());
    }
    Ok(())
}

#[cfg(unix)]
fn sync_directory(dir: &Path) -> std::io::Result<()> {
    File::open(dir)?.sync_all()
}
#[cfg(not(unix))]
fn sync_directory(_: &Path) -> std::io::Result<()> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn package_binds_payload_and_rejects_entry_escape() -> Result<()> {
        let state = tempfile::tempdir()?;
        let package = tempfile::tempdir()?;
        let store = Store::new(state.path());
        let binary = package.path().join("worker");
        fs::write(&binary, b"test bytes")?;
        let mut manifest = Manifest {
            plugin_id: "new.unregistered-id".into(),
            version: "1.0.0".into(),
            os: std::env::consts::OS.into(),
            arch: std::env::consts::ARCH.into(),
            entry: "../worker".into(),
            ipc_major: 1,
            ..Manifest::default()
        };
        let manifest_path = package.path().join("plugin.json");
        write_json(&manifest_path, &manifest)?;
        assert!(store.stage(package.path()).is_err());
        manifest.entry = "worker".into();
        write_json(&manifest_path, &manifest)?;
        let ok = store.stage(package.path())?;
        assert_eq!(ok, store.stage(package.path())?);
        fs::write(store.verify(&ok)?, b"changed")?;
        assert!(store.verify(&ok).is_err());
        Ok(())
    }
}
