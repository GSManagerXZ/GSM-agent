use crate::lifecycle::{Change, Runtime};
use crate::store::{check_dir, check_file, read_json, write_json};
use anyhow::{Context, Result, ensure};
use fs2::FileExt;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::Value;
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::task::JoinSet;
use tokio::time::{Instant, sleep};
use uuid::Uuid;

const POLL: Duration = Duration::from_millis(40);
const REQUEST_LIMIT: Duration = Duration::from_secs(60);

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Active {
    pub boot_id: String,
    pub build_id: String,
    pub pid: u32,
    pub admin_dir: String,
    pub probe_endpoint: Option<String>,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase", tag = "command")]
pub enum Request {
    Status,
    Snapshot,
    Change { change: Change },
    Stop,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
enum Reply {
    Success(Value),
    Failed(String),
}

pub enum Owner {
    Offline(OfflineLease),
    Online(Active),
}

pub struct OfflineLease {
    state: PathBuf,
    _lease: File,
}

impl OfflineLease {
    pub fn acquire(state: &Path) -> Result<Option<Self>> {
        Ok(take_lease(state)?.map(|lease| Self {
            state: state.to_owned(),
            _lease: lease,
        }))
    }

    pub fn state_directory(&self) -> &Path {
        &self.state
    }
}

pub fn node_busy(state: &Path) -> Result<Owner> {
    match OfflineLease::acquire(state)? {
        Some(lease) => Ok(Owner::Offline(lease)),
        None => Ok(Owner::Online(read_active(state)?)),
    }
}

pub fn read_active(state: &Path) -> Result<Active> {
    let active = read_json(&state.join("active-node.json"))
        .context("Agent is not ready; it may be starting or stopped")?;
    control_dir(state, &active)?;
    Ok(active)
}

pub fn forget_active(state: &Path) -> std::io::Result<()> {
    match fs::remove_file(state.join("active-node.json")) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

pub fn take_lease(state: &Path) -> Result<Option<File>> {
    let path = state.join("agent.lock");
    match fs::symlink_metadata(&path) {
        Ok(_) => check_file(&path)?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => (),
        Err(error) => return Err(error.into()),
    }
    let lease = File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)?;
    match FileExt::try_lock_exclusive(&lease) {
        Ok(()) => Ok(Some(lease)),
        Err(error) if error.raw_os_error() == fs2::lock_contended_error().raw_os_error() => {
            Ok(None)
        }
        Err(error) => Err(error.into()),
    }
}

pub fn publish(
    state: &Path,
    boot_id: String,
    build_id: String,
    probe_endpoint: Option<String>,
) -> Result<tempfile::TempDir> {
    let dir = tempfile::Builder::new()
        .prefix("admin-")
        .tempdir_in(state)?;
    let admin_dir = dir
        .path()
        .file_name()
        .and_then(|value| value.to_str())
        .context("invalid local control directory")?
        .to_owned();
    write_json(
        &state.join("active-node.json"),
        &Active {
            boot_id,
            build_id,
            pid: std::process::id(),
            admin_dir,
            probe_endpoint,
        },
    )?;
    Ok(dir)
}

fn control_dir(state: &Path, active: &Active) -> Result<PathBuf> {
    let suffix = active
        .admin_dir
        .strip_prefix("admin-")
        .context("invalid local control directory")?;
    ensure!(
        !suffix.is_empty()
            && suffix.len() <= 64
            && suffix.bytes().all(|b| b.is_ascii_alphanumeric()),
        "invalid local control directory"
    );
    let dir = state.join(&active.admin_dir);
    check_dir(&dir).context("local Agent stopped or restarted")?;
    Ok(dir)
}

pub async fn send<T: DeserializeOwned>(
    state: &Path,
    active: &Active,
    request: Request,
) -> Result<T> {
    let dir = control_dir(state, active)?;
    let id = Uuid::new_v4().simple().to_string();
    let response = dir.join(format!("{id}.reply"));
    let pending = dir.join(format!("{id}.request"));
    write_json(&pending, &request)?;
    let deadline = Instant::now() + REQUEST_LIMIT;
    loop {
        match fs::symlink_metadata(&response) {
            Ok(_) => {
                let reply: Reply = read_json(&response)?;
                let _ = fs::remove_file(response);
                return match reply {
                    Reply::Success(result) => Ok(serde_json::from_value(result)?),
                    Reply::Failed(error) => Err(anyhow::anyhow!("{error}")),
                };
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => (),
            Err(error) => return Err(error.into()),
        }
        if !dir.is_dir() || deadline <= Instant::now() {
            let unclaimed = fs::remove_file(&pending).is_ok();
            if unclaimed {
                anyhow::bail!("local operation timed out before being accepted");
            }
            anyhow::bail!("local operation result unknown; check state before retrying");
        }
        sleep(POLL).await;
    }
}

pub async fn serve(
    dir: PathBuf,
    runtime: Arc<Runtime>,
    log: gsm_runtime_log::Log,
) -> Result<StopAcknowledgement> {
    let mut next_warning = Instant::now();
    let mut changes = JoinSet::new();
    loop {
        let mut warning = None;
        while let Some(result) = changes.try_join_next() {
            if let Err(error) = result
                .map_err(anyhow::Error::from)
                .and_then(|result| result)
            {
                warning = Some(format!("{error:#}"));
            }
        }
        match fs::read_dir(&dir) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Err(error.into()),
            Err(error) => warning = Some(error.to_string()),
            Ok(entries) => {
                for entry in entries {
                    match handle_entry(&dir, &runtime, entry, &mut changes) {
                        Ok(Some(stop)) => return Ok(stop),
                        Ok(None) => (),
                        Err(error) => warning = Some(format!("{error:#}")),
                    }
                }
            }
        }
        if let Some(error) = warning
            && Instant::now() >= next_warning
        {
            log.warn(format!(
                "local control I/O failed; gRPC remains available: {error}"
            ));
            next_warning = Instant::now() + Duration::from_secs(10);
        }
        sleep(POLL).await;
    }
}

fn handle_entry(
    dir: &Path,
    runtime: &Arc<Runtime>,
    entry: std::io::Result<fs::DirEntry>,
    changes: &mut JoinSet<Result<()>>,
) -> Result<Option<StopAcknowledgement>> {
    let item = entry?;
    let name = item.file_name();
    let Some(id) = name.to_str().and_then(|name| name.strip_suffix(".request")) else {
        return Ok(None);
    };
    if id.len() != 32 || !id.bytes().all(|b| b.is_ascii_hexdigit()) || !item.file_type()?.is_file()
    {
        return Ok(None);
    }
    let claimed = dir.join(format!("{id}.claimed"));
    let reply_file = dir.join(format!("{id}.reply"));
    match fs::rename(item.path(), &claimed) {
        Ok(()) => (),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    }
    let request = read_json(&claimed);
    let _ = fs::remove_file(&claimed);
    let result = match request {
        Ok(Request::Status) => serde_json::to_value(runtime.status()).map_err(Into::into),
        Ok(Request::Snapshot) => serde_json::to_value(runtime.snapshot()).map_err(Into::into),
        Ok(Request::Change { change }) => {
            // 给独立强停请求保留入口，即使普通修改正在等待 Worker 清理。
            let limit = if matches!(change, Change::ForceStop { .. }) {
                80
            } else {
                64
            };
            if changes.len() >= limit {
                Err(anyhow::anyhow!(
                    "local plugin management queue is full; operation not executed"
                ))
            } else {
                let runtime = runtime.clone();
                changes.spawn(async move {
                    let result = runtime
                        .change(change)
                        .await
                        .and_then(|status| Ok(serde_json::to_value(status)?));
                    write_result(&reply_file, result)
                });
                return Ok(None);
            }
        }
        Ok(Request::Stop) => {
            write_json(&reply_file, &Reply::Success(Value::Null))?;
            return Ok(Some(StopAcknowledgement(reply_file)));
        }
        Err(error) => Err(error),
    };
    write_result(&reply_file, result)?;
    Ok(None)
}

fn write_result(path: &Path, result: Result<Value>) -> Result<()> {
    let reply = match result {
        Ok(value) => Reply::Success(value),
        Err(error) => Reply::Failed(format!("{error:#}")),
    };
    write_json(path, &reply)
}

pub struct StopAcknowledgement(PathBuf);
impl StopAcknowledgement {
    pub async fn delivered(self) {
        let end = Instant::now() + Duration::from_millis(900);
        while self.0.is_file() && Instant::now() < end {
            sleep(POLL).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reading_active_does_not_create_or_own_startup_lease() -> Result<()> {
        let state = tempfile::tempdir()?;
        assert!(read_active(state.path()).is_err());
        assert!(!state.path().join("agent.lock").exists());
        let lease = take_lease(state.path())?.expect("state owner");
        let published = publish(state.path(), "boot-a".into(), "build-a".into(), None)?;
        assert_eq!(read_active(state.path())?.boot_id, "boot-a");
        assert!(take_lease(state.path())?.is_none());
        drop(published);
        assert!(read_active(state.path()).is_err());
        drop(lease);
        assert!(take_lease(state.path())?.is_some());
        Ok(())
    }
}
