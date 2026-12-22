use crate::accounts::{Account, Accounts, BoundLogin};
use crate::config::Runtime;
use anyhow::{Context, Result, ensure};
use gsm_file_access::DirectoryProof;
use gsm_steam_maintenance::protocol::DirectoryLayout;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    path::{Path, PathBuf},
};
use uuid::Uuid;

const MAX_ACCOUNTS_FILE: u64 = 1024 * 1024;
const CONFLICT: &str =
    "[STEAM_RUNTIME_MISMATCH] 目标与已有 Steam 部署目录重叠，不能作原生首次安装；请另选独立目录";
#[cfg(windows)]
const PROBE: &str = "windows-probe.txt";
#[cfg(target_os = "linux")]
const PROBE: &str = "linux-probe.txt";

#[derive(Clone)]
pub(crate) struct Storage {
    root: PathBuf,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct DeploymentReceipt {
    pub(crate) directory: PathBuf,
    #[serde(default, skip_serializing_if = "Runtime::is_default")]
    pub(crate) runtime: Runtime,
    #[serde(default, skip_serializing_if = "DirectoryLayout::is_legacy")]
    pub(crate) directory_layout: DirectoryLayout,
    pub(crate) proof: DirectoryProof,
    pub(crate) app_id: String,
    pub(crate) login: BoundLogin,
    pub(crate) owns_all: bool,
}

pub(crate) struct AccountLease {
    pub(crate) id: Uuid,
    pub(crate) runtime: PathBuf,
    _lock: File,
}

impl Storage {
    pub(crate) fn open(state: &Path) -> Result<Self> {
        check_directory(state)?;
        let root = state.join("steam-deployment-data");
        private_dir(&root)?;
        private_dir(&root.join("accounts"))?;
        #[cfg(target_os = "linux")]
        private_dir(&root.join("native-accounts"))?;
        private_dir(&root.join("locks"))?;
        private_dir(&root.join("transient"))?;
        private_dir(&root.join("deployments"))?;
        Ok(Self { root })
    }

    pub(crate) fn read(&self) -> Result<Accounts> {
        let _lock = try_lock(&self.root.join("accounts.lock"))?;
        self.read_accounts()
    }

    pub(crate) fn update<T>(&self, change: impl FnOnce(&mut Accounts) -> Result<T>) -> Result<T> {
        let _lock = try_lock(&self.root.join("accounts.lock"))?;
        let mut accounts = self.read_accounts()?;
        let value = change(&mut accounts)?;
        let bytes = serde_json::to_vec(&accounts)?;
        ensure!(
            bytes.len() as u64 <= MAX_ACCOUNTS_FILE,
            "Steam 账号清单超过大小上限，未保存"
        );
        persist(&self.root.join("accounts.json"), &bytes)?;
        Ok(value)
    }

    fn read_accounts(&self) -> Result<Accounts> {
        let path = self.root.join("accounts.json");
        let Some(file) = open_existing(&path)? else {
            return Ok(Accounts::default());
        };
        let mut bytes = Vec::new();
        file.take(MAX_ACCOUNTS_FILE + 1).read_to_end(&mut bytes)?;
        ensure!(
            bytes.len() as u64 <= MAX_ACCOUNTS_FILE,
            "Steam 账号清单超过大小上限"
        );
        serde_json::from_slice(&bytes).context("读取 Steam 账号清单失败")
    }

    pub(crate) fn lock_account(&self, id: Uuid) -> Result<AccountLease> {
        self.lock_profile(id, Runtime::default())
    }

    // 同一账号共享锁和清单，但不能把宿主私有工具、登录凭据挂入 Docker helper。
    pub(crate) fn lock_profile(&self, id: Uuid, runtime: Runtime) -> Result<AccountLease> {
        ensure!(!id.is_nil(), "Steam 账号 ID 无效");
        Ok(AccountLease {
            id,
            runtime: self
                .root
                .join(if runtime.is_default() {
                    "accounts"
                } else {
                    "native-accounts"
                })
                .join(id.to_string()),
            _lock: try_lock(&self.root.join("locks").join(format!("{id}.lock")))?,
        })
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn clear_native_account(&self, lease: &AccountLease) -> Result<()> {
        remove_profile(&self.root.join("native-accounts").join(lease.id.to_string()))
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn native_marker(&self, task: Uuid) -> PathBuf {
        self.root.join("locks").join(format!("native-{task}"))
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn mark_native(&self, task: Uuid) -> Result<()> {
        let path = self.native_marker(task);
        File::create_new(&path)?.sync_all()?;
        sync_directory(path.parent().expect("任务标记有父目录"))?;
        Ok(())
    }

    pub(crate) fn cached(&self, lease: &AccountLease) -> Result<Account> {
        let accounts = self.read()?;
        let account = accounts
            .get(lease.id)
            .cloned()
            .context("原 Steam 账号已删除或尚未登录；请显式重新选择或重新认证")?;
        check_directory(&lease.runtime).context("原 Steam 账号缓存已丢失或无法隔离；请重新认证")?;
        Ok(account)
    }

    pub(crate) fn transient(&self, nonce: Uuid) -> Result<PathBuf> {
        let runtime = self.transient_path(nonce);
        private_dir(&runtime)?;
        Ok(runtime)
    }

    pub(crate) fn transient_path(&self, nonce: Uuid) -> PathBuf {
        self.root.join("transient").join(nonce.to_string())
    }

    pub(crate) fn clear_transient(&self, nonce: Uuid) -> Result<()> {
        remove_profile(&self.root.join("transient").join(nonce.to_string()))
    }

    pub(crate) fn lock_install(&self) -> Result<File> {
        try_lock(&self.root.join("locks/steamcmd.lock"))
    }

    pub(crate) fn managed_path(&self) -> PathBuf {
        self.root.join("steamcmd")
    }

    pub(crate) fn published(&self) -> Result<Option<PathBuf>> {
        let path = self.managed_path();
        match check_directory(&path) {
            Err(e)
                if e.downcast_ref::<io::Error>()
                    .is_some_and(|e| e.kind() == io::ErrorKind::NotFound) =>
            {
                return Ok(None);
            }
            result => result?,
        }
        // 未带发布回执的目录不能被当作本插件已验证的运行来源。
        for name in [crate::host::ENTRY, crate::host::LIBRARY, PROBE] {
            ensure!(
                open_existing(&path.join(name))?.is_some(),
                "受管 SteamCMD 文件缺失，请检查节点状态目录后重试"
            );
        }
        Ok(Some(crate::host::tool_path(&path)))
    }

    pub(crate) fn probe_matches(&self, key: &str, managed: bool) -> Result<bool> {
        let root = if managed {
            self.managed_path()
        } else {
            self.root.clone()
        };
        let Some(file) = open_existing(&root.join(PROBE))? else {
            return Ok(false);
        };
        let mut value = String::new();
        file.take(128).read_to_string(&mut value)?;
        Ok(value == key)
    }

    pub(crate) fn probe_saved(&self, key: &str, managed: bool) -> Result<()> {
        let root = if managed {
            self.managed_path()
        } else {
            self.root.clone()
        };
        persist(&root.join(PROBE), key.as_bytes())
    }

    pub(crate) fn publish(&self, candidate: &Path, key: &str) -> Result<()> {
        // 私有临时树与最终目录同卷；目录和已验证的探测回执一起可见。
        check_directory(candidate)?;
        let mut receipt = File::create_new(candidate.join(PROBE))?;
        receipt.write_all(key.as_bytes())?;
        receipt.sync_all()?;
        drop(receipt);
        fs::rename(candidate, self.managed_path())?;
        sync_directory(&self.root)?;
        Ok(())
    }

    fn deployment_path(&self, path: &Path) -> Result<PathBuf> {
        let path = path.to_str().context("Steam 部署路径不能表示为 Unicode")?;
        Ok(self
            .root
            .join("deployments")
            .join(format!("{:x}.json", Sha256::digest(path.as_bytes()))))
    }

    pub(crate) fn deployment(&self, path: &Path) -> Result<Option<DeploymentReceipt>> {
        let Some(file) = open_existing(&self.deployment_path(path)?)? else {
            return Ok(None);
        };
        let record = read_receipt(file)?;
        ensure!(
            record.directory == path,
            "Steam 部署目录归属记录不对应当前路径"
        );
        Ok(Some(record))
    }

    pub(crate) fn check_native_target(&self, directory: &Path) -> Result<()> {
        // 旧 Docker 的回执在挂载根，而实际服务端位于其 server 子目录；不能借子目录绕过。
        for parent in directory.ancestors().skip(1) {
            ensure!(self.deployment(parent)?.is_none(), CONFLICT);
        }
        Ok(())
    }

    // 反向重叠只可能发生在非空目录，只查插件已发布的回执，不遍历用户目录。
    pub(crate) fn check_native_descendants(&self, directory: &Path) -> Result<()> {
        for entry in fs::read_dir(self.root.join("deployments"))? {
            let path = entry?.path();
            if path.extension().is_some_and(|ext| ext == "json")
                && let Some(file) = open_existing(&path)?
            {
                let record = read_receipt(file)?;
                ensure!(
                    !record.directory.starts_with(directory) || !record.directory.try_exists()?,
                    CONFLICT
                );
            }
        }
        Ok(())
    }

    pub(crate) fn record_deployment(&self, record: &DeploymentReceipt) -> Result<()> {
        persist(
            &self.deployment_path(&record.directory)?,
            &serde_json::to_vec(record)?,
        )
    }
}

fn read_receipt(file: File) -> Result<DeploymentReceipt> {
    let mut bytes = Vec::new();
    file.take(32_769).read_to_end(&mut bytes)?;
    ensure!(bytes.len() <= 32_768, "Steam 目录归属记录超过大小上限");
    serde_json::from_slice(&bytes).context("Steam 部署目录归属记录损坏")
}

impl AccountLease {
    pub(crate) fn prepare(&self) -> Result<bool> {
        private_dir(&self.runtime)
    }

    pub(crate) fn clear(&self) -> Result<()> {
        remove_profile(&self.runtime)
    }
}

fn remove_profile(runtime: &Path) -> Result<()> {
    match check_directory(runtime) {
        Ok(()) => {
            fs::remove_dir_all(runtime).context("删除 Steam 私有运行目录失败；请查询原操作")?
        }
        Err(error)
            if error
                .downcast_ref::<io::Error>()
                .is_some_and(|e| e.kind() == io::ErrorKind::NotFound) =>
        {
            ()
        }
        Err(error) => return Err(error),
    }
    sync_directory(runtime.parent().context("Steam 缓存目录没有父目录")?)?;
    Ok(())
}

fn persist(path: &Path, bytes: &[u8]) -> Result<()> {
    let parent = path.parent().context("Steam 状态路径没有父目录")?;
    let mut staging = tempfile::NamedTempFile::new_in(parent)?;
    staging.write_all(bytes)?;
    staging.as_file().sync_all()?;
    staging.persist(path)?;
    sync_directory(parent)?;
    Ok(())
}

// 只以持锁期间原子创建目录的结果区分新缓存与旧缓存。
pub(crate) fn private_dir(path: &Path) -> Result<bool> {
    let builder = fs::DirBuilder::new();
    #[cfg(unix)]
    let builder = {
        use std::os::unix::fs::DirBuilderExt;
        let mut builder = builder;
        builder.mode(0o700);
        builder
    };
    let created = match builder.create(path) {
        Ok(()) => {
            sync_directory(path.parent().context("Steam 状态目录没有父目录")?)?;
            true
        }
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => false,
        Err(error) => return Err(error.into()),
    };
    check_directory(path)?;
    Ok(created)
}

fn check_directory(path: &Path) -> Result<()> {
    let meta = fs::symlink_metadata(path)?;
    ensure!(
        meta.is_dir() && !redirected(&meta),
        "拒绝使用非普通 Steam 状态目录"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        ensure!(
            meta.mode() & 0o077 == 0,
            "Steam 状态目录不能供其他宿主用户读取"
        );
    }
    Ok(())
}

fn redirected(meta: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        meta.file_attributes() & 0x400 != 0
    }
    #[cfg(not(windows))]
    {
        meta.file_type().is_symlink()
    }
}

fn open_existing(path: &Path) -> Result<Option<File>> {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    ensure!(
        meta.is_file() && !redirected(&meta),
        "Steam 状态文件不是普通文件"
    );
    Ok(Some(File::open(path)?))
}

fn try_lock(path: &Path) -> Result<File> {
    // 锁放在 Agent 私有状态目录中，不跟随账号缓存删除。
    if let Ok(meta) = fs::symlink_metadata(path) {
        ensure!(
            meta.is_file() && !redirected(&meta),
            "Steam 锁文件不是普通文件"
        );
    }
    let mut options = OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let file = options.open(path)?;
    match file.try_lock() {
        Ok(()) => Ok(file),
        Err(std::fs::TryLockError::WouldBlock) => {
            anyhow::bail!("此 Steam 资源有未完成操作，请稍后查询")
        }
        Err(std::fs::TryLockError::Error(error)) => Err(error.into()),
    }
}

fn sync_directory(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    return File::open(path)?.sync_all();
    #[cfg(not(unix))]
    {
        let _ = path;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::accounts::{BoundLogin, LoginChoice};

    #[test]
    fn install_lock_is_exclusive_during_concurrent_publish() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let state = temp.path().join("state");
        private_dir(&state)?;
        let storage = Storage::open(&state)?;
        let lock = storage.lock_install()?;
        let candidate = storage.root.join("candidate");
        private_dir(&candidate)?;
        for name in [crate::host::ENTRY, crate::host::LIBRARY] {
            let path = candidate.join(name);
            fs::create_dir_all(path.parent().unwrap())?;
            fs::write(path, b"fixture")?;
        }
        let second = std::thread::spawn(move || {
            let second = Storage::open(&state).unwrap();
            assert!(second.lock_install().is_err());
            assert!(second.published().unwrap().is_none());
            second
        })
        .join()
        .unwrap();
        storage.publish(&candidate, "verified")?;
        drop(lock);
        assert!(second.lock_install().is_ok());
        assert!(second.published()?.is_some());
        assert!(second.probe_matches("verified", true)?);
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_profiles_share_an_account_lock_but_not_tool_or_login_files() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let state = temp.path().join("state");
        private_dir(&state)?;
        let storage = Storage::open(&state)?;
        let id = Uuid::new_v4();
        let native = storage.lock_profile(id, Runtime::Native)?;
        assert!(native.prepare()?);
        assert!(storage.lock_account(id).is_err());
        let profile = native.runtime.clone();
        drop(native);
        let docker = storage.lock_account(id)?;
        assert!(docker.prepare()?);
        assert_ne!(docker.runtime, profile);
        storage.clear_native_account(&docker)?;
        assert!(!profile.exists() && docker.runtime.is_dir());
        Ok(())
    }

    #[test]
    fn cache_binding_survives_worker_reopen_and_delete_only_removes_its_own_cache() {
        let temp = tempfile::tempdir().unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(temp.path(), fs::Permissions::from_mode(0o700)).unwrap();
        }
        let storage = Storage::open(temp.path()).unwrap();
        let id = Uuid::new_v4();
        let other = Uuid::new_v4();
        let leased = storage.lock_account(id).unwrap();
        assert!(leased.prepare().unwrap());
        assert!(!leased.prepare().unwrap());
        let unrelated = storage.lock_account(other).unwrap();
        unrelated.prepare().unwrap();
        storage
            .update(|accounts| {
                accounts
                    .authenticated(Account {
                        account_id: id,
                        login_name: "steam_user".into(),
                        authenticated_at_ms: 1,
                    })
                    .unwrap();
                Ok(())
            })
            .unwrap();
        let reopened = Storage::open(temp.path()).unwrap();
        assert!(reopened.lock_account(id).is_err());
        assert_eq!(
            reopened.read().unwrap().bind(LoginChoice::default()),
            Ok(BoundLogin::Account { account_id: id })
        );
        assert_eq!(reopened.cached(&leased).unwrap().login_name, "steam_user");
        leased.clear().unwrap();
        assert!(!leased.runtime.exists());
        assert!(unrelated.runtime.is_dir());
        assert!(reopened.cached(&leased).is_err());
        storage
            .update(|accounts| {
                accounts.forget(id).unwrap();
                Ok(())
            })
            .unwrap();
        assert_eq!(
            reopened.read().unwrap().bind(LoginChoice::default()),
            Ok(BoundLogin::Anonymous)
        );
    }
}
