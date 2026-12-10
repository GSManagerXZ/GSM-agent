use crate::model::PROTOCOL_VERSION;
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::fs::{self, File, OpenOptions};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};
use uuid::Uuid;

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum OwnerState {
    Starting,
    Running,
    Retiring,
    Stopped,
    Lost,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct OwnerRecord {
    pub protocol: u32,
    pub node_id: Uuid,
    pub owner_id: Uuid,
    pub state: OwnerState,
    pub pid: u32,
    pub started_at_unix_ms: u64,
    #[cfg(target_os = "linux")]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub boot: Option<crate::boot::BootIdentity>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LostOwnerDiagnostic {
    pub protocol: u32,
    pub node_id: Uuid,
    pub owner_id: Uuid,
    pub pid: u32,
    pub started_at_unix_ms: u64,
    pub lost_at_unix_ms: u64,
    pub reason: String,
    #[cfg(target_os = "linux")]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub boot: Option<crate::boot::BootIdentity>,
}

pub struct RunnerOwnership {
    state_dir: PathBuf,
    record: OwnerRecord,
    runner_lock: File,
    _activation_lock: File,
    released: bool,
}

impl RunnerOwnership {
    pub fn acquire(state_dir: &Path, node_id: Uuid) -> Result<Self> {
        let directory = state_dir.join("terminal-pty");
        fs::create_dir_all(&directory).context("cannot create terminal-pty state directory")?;
        set_private_dir(&directory)?;
        let activation_path = state_dir.join("terminal-pty.activation.lock");
        let activation_lock = open_lock(&activation_path)?;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        loop {
            match activation_lock.try_lock() {
                Ok(()) => break,
                Err(std::fs::TryLockError::WouldBlock) if std::time::Instant::now() < deadline => {
                    std::thread::sleep(std::time::Duration::from_millis(50));
                }
                Err(error) => {
                    bail!("cannot acquire activation/owner lock within startup deadline: {error}")
                }
            }
        }
        let runner_path = directory.join("runner.lock");
        let runner_lock = open_lock(&runner_path)?;
        runner_lock
            .try_lock()
            .context("another Runner owns this node")?;

        let owner_path = directory.join("owner.json");
        if owner_path.exists() {
            let previous: OwnerRecord = serde_json::from_slice(&fs::read(&owner_path)?)
                .context("existing owner.json is invalid; refusing to replace owner identity")?;
            if previous.node_id != node_id {
                bail!("existing Runner owner belongs to another node");
            }
            if previous.state != OwnerState::Stopped && previous.state != OwnerState::Lost {
                bail!("previous Runner exit is not confirmed; refusing to replace owner claim");
            }
            if previous.state == OwnerState::Lost
                && !lost_diagnostic_path(state_dir, previous.owner_id).is_file()
            {
                bail!("lost Runner diagnostic is missing; refusing to replace owner claim");
            }
        }
        let record = OwnerRecord {
            protocol: PROTOCOL_VERSION,
            node_id,
            owner_id: Uuid::new_v4(),
            state: OwnerState::Starting,
            pid: std::process::id(),
            started_at_unix_ms: now_unix_ms()?,
            #[cfg(target_os = "linux")]
            boot: match crate::boot::BootIdentity::current() {
                Ok(boot) => Some(boot),
                Err(error) => {
                    eprintln!(
                        "WARN 无法记录 PTY Runner 的 Linux 启动身份，不能自动恢复遗失所有者：{error:#}"
                    );
                    None
                }
            },
        };
        write_record(&directory, &record)?;
        let mut owner = Self {
            state_dir: state_dir.to_owned(),
            record,
            runner_lock,
            _activation_lock: activation_lock,
            released: false,
        };
        owner.release_activation_lock()?;
        Ok(owner)
    }

    pub fn record(&self) -> &OwnerRecord {
        &self.record
    }

    pub fn set_running(&mut self) -> Result<()> {
        self.update(OwnerState::Running)
    }

    pub fn set_retiring(&mut self) -> Result<()> {
        self.update(OwnerState::Retiring)
    }

    pub fn release_cleanly(&mut self) -> Result<()> {
        self.update(OwnerState::Stopped)?;
        sync_directory(&self.state_dir.join("terminal-pty"))?;
        self.runner_lock.unlock()?;
        self.released = true;
        Ok(())
    }

    fn update(&mut self, state: OwnerState) -> Result<()> {
        self.record.state = state;
        write_record(&self.state_dir.join("terminal-pty"), &self.record)
    }

    fn release_activation_lock(&mut self) -> Result<()> {
        self._activation_lock.unlock()?;
        Ok(())
    }
}

impl Drop for RunnerOwnership {
    fn drop(&mut self) {
        if !self.released {
            let _ = self.runner_lock.unlock();
        }
    }
}

pub fn read_owner(state_dir: &Path) -> Result<Option<OwnerRecord>> {
    let path = state_dir.join("terminal-pty").join("owner.json");
    match fs::read(path) {
        Ok(bytes) => Ok(Some(
            serde_json::from_slice(&bytes).context("invalid Runner owner record")?,
        )),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

pub fn lost_diagnostic_path(state_dir: &Path, owner_id: Uuid) -> PathBuf {
    state_dir
        .join("terminal-pty-owner-history")
        .join(format!("{owner_id}.json"))
}

pub struct RunnerLock {
    _file: File,
}

pub struct RecoveryProof {
    pub owner_id: Uuid,
    pub diagnostic: PathBuf,
    _runner_lock: RunnerLock,
}

pub fn try_lock_runner(state_dir: &Path) -> Result<Option<RunnerLock>> {
    let path = state_dir.join("terminal-pty").join("runner.lock");
    let metadata = fs::symlink_metadata(&path).context("缺少旧 Runner 生命周期锁")?;
    ensure!(
        is_regular_plain_file(&metadata),
        "Runner 生命周期锁不是普通文件"
    );
    let file = OpenOptions::new().read(true).write(true).open(&path)?;
    match file.try_lock() {
        Ok(()) => Ok(Some(RunnerLock { _file: file })),
        Err(std::fs::TryLockError::WouldBlock) => Ok(None),
        Err(error) => Err(error).context("无法验证 Runner 生命周期锁"),
    }
}

/// 在调用方已持有 activation.lock 和 runner.lock 时，重新核对 owner、激活标记和 IPC 端点后记录遗失。
pub async fn recover_stale(
    state_dir: &Path,
    expected: &OwnerRecord,
    reason: &str,
    runner_lock: RunnerLock,
) -> Result<RecoveryProof> {
    let node_id = expected.node_id;
    let expected_owner_id = expected.owner_id;
    ensure!(
        !reason.trim().is_empty() && reason.len() <= 1024,
        "恢复原因必须为 1 至 1024 字节"
    );
    let directory = state_dir.join("terminal-pty");
    let first = read_owner(state_dir)?.context("缺少待恢复的 Runner owner 记录")?;
    ensure!(
        &first == expected && first.protocol == PROTOCOL_VERSION && !first.owner_id.is_nil(),
        "待恢复的 Runner 身份已变化或无效"
    );
    ensure!(
        matches!(
            first.state,
            OwnerState::Starting | OwnerState::Running | OwnerState::Retiring
        ),
        "Runner 状态不允许做遗失恢复"
    );
    for marker in ["activate.marker", "activate", "activate.dev"] {
        ensure!(
            !path_exists_no_follow(&directory.join(marker))?,
            "Runner 仍有激活标记，不能判断为异常退出"
        );
    }

    let second = read_owner(state_dir)?.context("二次核对时 Runner owner 记录消失")?;
    ensure!(second == first, "锁定后 Runner owner 记录发生变化");
    for marker in ["activate.marker", "activate", "activate.dev"] {
        ensure!(
            !path_exists_no_follow(&directory.join(marker))?,
            "Runner 激活标记在二次核对时出现"
        );
    }

    ensure!(
        crate::ipc::endpoint_absent(state_dir, node_id)
            .await
            .context("无法核实 Runner IPC 端点状态")?,
        "旧 Runner IPC 端点仍可连接；拒绝遗失恢复"
    );

    let diagnostic = LostOwnerDiagnostic {
        protocol: second.protocol,
        node_id,
        owner_id: expected_owner_id,
        pid: second.pid,
        started_at_unix_ms: second.started_at_unix_ms,
        lost_at_unix_ms: now_unix_ms()?,
        reason: reason.to_owned(),
        #[cfg(target_os = "linux")]
        boot: second.boot.clone(),
    };
    let history_directory = state_dir.join("terminal-pty-owner-history");
    create_private_directory(&history_directory)?;
    let diagnostic_path = lost_diagnostic_path(state_dir, expected_owner_id);
    write_new_diagnostic(&history_directory, &diagnostic_path, &diagnostic)?;
    let mut lost_claim = second;
    lost_claim.state = OwnerState::Lost;
    write_record(&directory, &lost_claim)?;
    Ok(RecoveryProof {
        owner_id: expected_owner_id,
        diagnostic: diagnostic_path,
        _runner_lock: runner_lock,
    })
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OwnerProbe {
    Absent,
    Retired { owner_id: Uuid },
    Lost { owner_id: Uuid, diagnostic: PathBuf },
    Online { owner_id: Uuid, protocol: u32 },
    Unknown { reason: String },
}

pub async fn probe_owner(state_dir: &Path, node_id: Uuid) -> OwnerProbe {
    let claim = match read_owner(state_dir) {
        Ok(claim) => claim,
        Err(error) => {
            return OwnerProbe::Unknown {
                reason: error.to_string(),
            };
        }
    };
    if let Some(claim) = &claim {
        if claim.node_id != node_id || claim.protocol != PROTOCOL_VERSION || claim.owner_id.is_nil()
        {
            return OwnerProbe::Unknown {
                reason: "持久所有者记录与节点或协议不匹配".into(),
            };
        }
    }
    let expected = claim.as_ref().map(|owner| owner.owner_id);
    match crate::ipc::hello(state_dir, node_id, expected).await {
        Ok(owner_id) => match claim {
            Some(claim)
                if claim.owner_id == owner_id
                    && claim.state != OwnerState::Lost
                    && claim.state != OwnerState::Stopped =>
            {
                OwnerProbe::Online {
                    owner_id,
                    protocol: claim.protocol,
                }
            }
            Some(_) => OwnerProbe::Unknown {
                reason: "IPC 所有者与已退役/遗失 claim 不一致".into(),
            },
            None => OwnerProbe::Unknown {
                reason: "IPC 端点在线但缺少持久 owner.json".into(),
            },
        },
        Err(error) => {
            let endpoint_absent = matches!(
                error.as_io_kind(),
                Some(ErrorKind::NotFound) | Some(ErrorKind::ConnectionRefused)
            );
            match claim {
                None if endpoint_absent => OwnerProbe::Absent,
                Some(claim) if endpoint_absent && claim.state == OwnerState::Stopped => {
                    OwnerProbe::Retired {
                        owner_id: claim.owner_id,
                    }
                }
                Some(claim) if endpoint_absent && claim.state == OwnerState::Lost => {
                    OwnerProbe::Lost {
                        owner_id: claim.owner_id,
                        diagnostic: lost_diagnostic_path(state_dir, claim.owner_id),
                    }
                }
                _ => OwnerProbe::Unknown {
                    reason: error.to_string(),
                },
            }
        }
    }
}

fn now_unix_ms() -> Result<u64> {
    u64::try_from(SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis())
        .context("Runner 时间超出可表示范围")
}

fn path_exists_no_follow(path: &Path) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.into()),
    }
}

fn is_regular_plain_file(metadata: &fs::Metadata) -> bool {
    if !metadata.is_file() || metadata.file_type().is_symlink() {
        return false;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0
    }
    #[cfg(not(windows))]
    {
        true
    }
}

fn open_lock(path: &Path) -> Result<File> {
    OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .open(path)
        .with_context(|| format!("cannot open lock {}", path.display()))
}

fn write_record(directory: &Path, record: &OwnerRecord) -> Result<()> {
    let destination = directory.join("owner.json");
    let temporary = directory.join(format!("owner.{}.tmp", Uuid::new_v4()));
    let bytes = serde_json::to_vec(record)?;
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temporary)?;
    set_private_file(&temporary)?;
    use std::io::Write;
    file.write_all(&bytes)?;
    file.sync_all()?;
    drop(file);
    fs::rename(&temporary, &destination).context("cannot atomically update Runner owner record")?;
    sync_directory(directory)?;
    Ok(())
}

fn write_new_diagnostic(
    directory: &Path,
    path: &Path,
    diagnostic: &LostOwnerDiagnostic,
) -> Result<()> {
    let temporary = directory.join(format!(".owner-{}.tmp", Uuid::new_v4()));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temporary)?;
    set_private_file(&temporary)?;
    use std::io::Write;
    file.write_all(&serde_json::to_vec(diagnostic)?)?;
    file.sync_all()?;
    drop(file);
    match fs::hard_link(&temporary, path) {
        Ok(()) => {}
        Err(error) if error.kind() == ErrorKind::AlreadyExists => {
            let metadata = fs::symlink_metadata(path)?;
            ensure!(
                is_regular_plain_file(&metadata) && metadata.len() <= 8192,
                "遗失诊断路径不是普通小文件"
            );
            let existing: LostOwnerDiagnostic = serde_json::from_slice(&fs::read(path)?)?;
            ensure!(
                existing.owner_id == diagnostic.owner_id
                    && existing.node_id == diagnostic.node_id
                    && existing.protocol == diagnostic.protocol
                    && existing.pid == diagnostic.pid
                    && existing.started_at_unix_ms == diagnostic.started_at_unix_ms
                    && !existing.reason.trim().is_empty(),
                "遗失诊断路径冲突"
            );
            #[cfg(target_os = "linux")]
            ensure!(existing.boot == diagnostic.boot, "遗失诊断的启动身份冲突");
        }
        Err(error) => return Err(error.into()),
    }
    fs::remove_file(temporary)?;
    sync_directory(directory)?;
    Ok(())
}

fn create_private_directory(path: &Path) -> Result<()> {
    match fs::create_dir(path) {
        Ok(()) => set_private_dir(path),
        Err(error) if error.kind() == ErrorKind::AlreadyExists => {
            let metadata = fs::symlink_metadata(path)?;
            ensure!(
                metadata.is_dir() && !metadata.file_type().is_symlink(),
                "遗失诊断目录不是普通目录"
            );
            Ok(())
        }
        Err(error) => Err(error.into()),
    }
}

#[cfg(unix)]
fn sync_directory(directory: &Path) -> Result<()> {
    File::open(directory)?.sync_all()?;
    Ok(())
}

#[cfg(not(unix))]
fn sync_directory(_directory: &Path) -> Result<()> {
    Ok(())
}

#[cfg(unix)]
fn set_private_dir(path: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    Ok(())
}

#[cfg(not(unix))]
fn set_private_dir(_path: &Path) -> Result<()> {
    Ok(())
}

#[cfg(unix)]
fn set_private_file(path: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    Ok(())
}

#[cfg(not(unix))]
fn set_private_file(_path: &Path) -> Result<()> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn starts_and_cleanly_retires_one_owner() {
        let root = tempfile::tempdir().unwrap();
        let node_id = Uuid::new_v4();
        let mut owner = RunnerOwnership::acquire(root.path(), node_id).unwrap();
        assert_eq!(
            read_owner(root.path()).unwrap().unwrap().state,
            OwnerState::Starting
        );
        owner.set_running().unwrap();
        assert!(RunnerOwnership::acquire(root.path(), node_id).is_err());
        owner.set_retiring().unwrap();
        owner.release_cleanly().unwrap();
        assert_eq!(
            read_owner(root.path()).unwrap().unwrap().state,
            OwnerState::Stopped
        );
        let _next = RunnerOwnership::acquire(root.path(), node_id).unwrap();
    }

    #[test]
    fn refuses_to_replace_unconfirmed_claim_after_owner_lock_releases() {
        let root = tempfile::tempdir().unwrap();
        let node_id = Uuid::new_v4();
        let owner = RunnerOwnership::acquire(root.path(), node_id).unwrap();
        drop(owner);
        assert!(RunnerOwnership::acquire(root.path(), node_id).is_err());
    }
}
