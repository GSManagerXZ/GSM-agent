use crate::model::{Instance, Run, State};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::Value;
use std::{
    collections::BTreeMap,
    fs::{self, OpenOptions},
    io::{self, Read, Write},
    path::{Path, PathBuf},
};
use uuid::Uuid;

#[derive(Clone, Default, Deserialize, Serialize)]
pub struct Data {
    pub instances: BTreeMap<Uuid, Instance>,
    pub runs: BTreeMap<Uuid, Vec<Run>>,
    pub operations: BTreeMap<String, Operation>,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Operation {
    pub fingerprint: String,
    pub owner_id: Uuid,
    pub instance_id: Uuid,
    pub result: Option<std::result::Result<Value, crate::wire::Fault>>,
}

impl Data {
    pub fn update_run(&mut self, instance_id: Uuid, run: Run) {
        let runs = self.runs.entry(instance_id).or_default();
        if let Some(previous) = runs.iter_mut().find(|value| value.run_id == run.run_id) {
            *previous = run.clone();
        } else {
            runs.push(run.clone());
        }
        self.instances
            .get_mut(&instance_id)
            .expect("existing instance")
            .set_run(run);
    }

    pub fn stale(&mut self) {
        let stale: Vec<_> = self
            .instances
            .values()
            .filter(|value| value.state.busy())
            .filter_map(|value| {
                let mut run = value.run.clone()?;
                run.state = State::Unknown;
                run.terminal_capable = false;
                run.error = Some("无法向原 Runner 核实此运行，未认领进程或重放操作".into());
                Some((value.instance_id, run))
            })
            .collect();
        for (id, run) in stale {
            self.update_run(id, run);
        }
    }
}

pub fn directory(state: &Path) -> PathBuf {
    state.join("process-native-data")
}
pub fn read_data(state: &Path) -> Result<Data> {
    Ok(read_json(&directory(state).join("instances.json"))?.unwrap_or_default())
}
pub fn persist(state: &Path, data: &Data) -> Result<()> {
    atomic_json(&directory(state).join("instances.json"), data)
}

pub fn read_json<T: DeserializeOwned>(path: &Path) -> Result<Option<T>> {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    ensure!(
        meta.is_file() && !redirected(&meta),
        "拒绝读取非普通持久文件 {}",
        path.display()
    );
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.custom_flags(windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let file = options.open(path)?;
    let meta = file.metadata()?;
    ensure!(
        meta.is_file() && !redirected(&meta),
        "持久文件已变化 {}",
        path.display()
    );
    const LIMIT: u64 = 128 * 1024 * 1024;
    let mut bytes = Vec::new();
    file.take(LIMIT + 1).read_to_end(&mut bytes)?;
    ensure!(bytes.len() as u64 <= LIMIT, "持久业务状态超过安全读取上限");
    serde_json::from_slice(&bytes)
        .map(Some)
        .with_context(|| format!("解析持久文件 {} 失败", path.display()))
}

pub fn atomic_json(path: &Path, data: &impl Serialize) -> Result<()> {
    let directory = path.parent().context("无持久目录")?;
    let temp = directory.join(format!(".state-{}.tmp", Uuid::new_v4()));
    let result = (|| {
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&temp)?;
        let body = serde_json::to_vec(data)?;
        ensure!(body.len() <= 128 * 1024 * 1024, "持久业务状态超过写入上限");
        file.write_all(&body)?;
        file.sync_all()?;
        drop(file);
        replace(&temp, path)?;
        #[cfg(unix)]
        fs::File::open(directory)?.sync_all()?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(temp);
    }
    result.with_context(|| format!("保存持久文件 {} 失败", path.display()))
}

#[cfg(unix)]
fn replace(from: &Path, to: &Path) -> io::Result<()> {
    fs::rename(from, to)
}
#[cfg(windows)]
fn replace(from: &Path, to: &Path) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::{
        MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW,
    };
    let source: Vec<_> = from.as_os_str().encode_wide().chain([0]).collect();
    let destination: Vec<_> = to.as_os_str().encode_wide().chain([0]).collect();
    if unsafe {
        MoveFileExW(
            source.as_ptr(),
            destination.as_ptr(),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn redirected(meta: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        meta.file_attributes() & 0x400 != 0
    }
    #[cfg(unix)]
    {
        meta.file_type().is_symlink()
    }
}
