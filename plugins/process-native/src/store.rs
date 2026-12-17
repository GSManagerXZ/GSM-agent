use crate::model::{Instance, Run, State, now_ms};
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
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub save_requests: BTreeMap<Uuid, SaveRecord>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_autostart_boot_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_host_boot_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) jdk_usage: Option<crate::service::jdk::Usage>,
}

#[derive(Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
pub enum SaveRecord {
    Applied,
    Sealed { instance_id: Uuid, revision: u64 },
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
        self.stale_with_host_boot(None);
    }

    /// 把上次仍在运行的代次标记为不可认领。能确认宿主机重启过时，旧进程必然已消失，
    /// 可以给出确定的已结束状态；否则保留未知，不把失联当成退出。
    pub fn stale_with_host_boot(&mut self, host_boot_id: Option<&str>) {
        let host_rebooted = matches!(
            (self.last_host_boot_id.as_deref(), host_boot_id),
            (Some(previous), Some(current))
                if !previous.is_empty() && !current.is_empty() && previous != current
        );
        let stale: Vec<_> = self
            .instances
            .values()
            .filter(|value| value.state.busy())
            .filter_map(|value| {
                let mut run = value.run.clone()?;
                run.terminal_capable = false;
                run.managed_stdin = false;
                if host_rebooted {
                    run.state = State::Exited;
                    run.exited_at_ms = Some(now_ms());
                    run.error = Some("宿主机已重启，旧运行已结束".into());
                } else {
                    run.state = State::Unknown;
                    run.error = Some("无法向原 Runner 核实此运行，未认领进程或重放操作".into());
                }
                Some((value.instance_id, run))
            })
            .collect();
        for (id, run) in stale {
            self.update_run(id, run);
        }
        if host_boot_id.is_some() {
            self.last_host_boot_id = host_boot_id.map(str::to_owned);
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::events::EventPolicy;
    use crate::model::{Config, Mode};

    fn instance(id: Uuid, name: &str, state: State) -> Instance {
        Instance {
            instance_id: id,
            name: name.into(),
            config: Config {
                mode: Mode::Native,
                program: "sample".into(),
                args: vec![],
                cwd: None,
                record_logs: false,
                limits: Default::default(),
                cpu_cores: None,
                environment_id: None,
                cols: None,
                rows: None,
                stop_on_stdin_eof: false,
                managed_stdin: None,
            },
            revision: 0,
            state,
            run: None,
            events: EventPolicy::default(),
            event_state: Default::default(),
            manual_stop_run_id: None,
        }
    }

    fn busy() -> (Data, Uuid) {
        let mut data = Data::default();
        let id = Uuid::new_v4();
        data.instances
            .insert(id, instance(id, "busy", State::Running));
        let mut run = Run::starting(&data.instances[&id].config);
        run.state = State::Running;
        run.started_at_ms = Some(1);
        run.pid = Some(1);
        run.terminal_capable = true;
        data.update_run(id, run);
        let settled = Uuid::new_v4();
        data.instances
            .insert(settled, instance(settled, "settled", State::Stopped));
        (data, id)
    }

    #[test]
    fn stale_runs_stay_unknown_until_a_different_host_boot_id_is_proven() {
        let (mut data, id) = busy();
        let run_id = data.runs[&id][0].run_id;
        data.stale_with_host_boot(Some("boot-a"));
        assert_eq!(data.instances[&id].state, State::Unknown);
        assert_eq!(data.runs[&id][0].state, State::Unknown);
        assert!(!data.runs[&id][0].terminal_capable);
        assert_eq!(
            data.runs[&id][0].error.as_deref(),
            Some("无法向原 Runner 核实此运行，未认领进程或重放操作")
        );
        assert_eq!(data.last_host_boot_id.as_deref(), Some("boot-a"));
        // 同一开机标识、缺失标识都不证明重启过。
        for current in [Some("boot-a"), None] {
            data.stale_with_host_boot(current);
            assert_eq!(data.instances[&id].state, State::Unknown);
        }
        assert_eq!(data.last_host_boot_id.as_deref(), Some("boot-a"));
        data.stale_with_host_boot(Some("boot-b"));
        let run = &data.runs[&id][0];
        assert_eq!(data.instances[&id].state, State::Exited);
        assert_eq!(run.state, State::Exited);
        assert!(run.exited_at_ms.is_some());
        assert!(!run.terminal_capable);
        assert_eq!(run.error.as_deref(), Some("宿主机已重启，旧运行已结束"));
        // 只改状态：运行身份与历史字段保留，不伪造退出码或信号。
        assert_eq!(
            (run.run_id, run.started_at_ms, run.pid),
            (run_id, Some(1), Some(1))
        );
        assert_eq!(
            (run.exit_code, run.signal, run.signal_name.as_deref()),
            (None, None, None)
        );
        assert_eq!(data.last_host_boot_id.as_deref(), Some("boot-b"));
        assert_eq!(data.runs[&id].len(), 1);
        // 已停止的实例不受影响。
        assert_eq!(
            data.instances
                .values()
                .filter(|instance| instance.state == State::Stopped)
                .count(),
            1
        );
    }

    #[test]
    fn empty_or_unchanged_host_boot_ids_never_claim_a_reboot() {
        let (mut data, id) = busy();
        data.last_host_boot_id = Some(String::new());
        data.stale_with_host_boot(Some("boot-b"));
        assert_eq!(data.instances[&id].state, State::Unknown);
        // 兼容入口等价于不带宿主开机标识。
        data.stale();
        assert_eq!(data.instances[&id].state, State::Unknown);
        assert_eq!(data.last_host_boot_id.as_deref(), Some("boot-b"));
        data.stale_with_host_boot(Some(""));
        assert_eq!(data.instances[&id].state, State::Unknown);
        assert_eq!(data.last_host_boot_id.as_deref(), Some(""));
        data.stale_with_host_boot(Some("boot-c"));
        assert_eq!(
            data.instances[&id].state,
            State::Unknown,
            "空的旧标识不能证明重启"
        );
        data.stale_with_host_boot(Some("boot-d"));
        assert_eq!(data.instances[&id].state, State::Exited);
    }

    #[test]
    fn boot_ids_round_trip_and_legacy_files_keep_defaults() {
        let root = tempfile::tempdir().unwrap();
        fs::create_dir_all(directory(root.path())).unwrap();
        let (data, id) = busy();
        persist(root.path(), &data).unwrap();
        let path = directory(root.path()).join("instances.json");
        let raw: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert!(raw.get("last_host_boot_id").is_none());
        assert!(raw.get("last_autostart_boot_id").is_none());
        let mut data = data;
        data.stale_with_host_boot(Some("boot-a"));
        data.last_autostart_boot_id = Some("agent-1".into());
        persist(root.path(), &data).unwrap();
        let loaded = read_data(root.path()).unwrap();
        assert_eq!(loaded.last_host_boot_id.as_deref(), Some("boot-a"));
        assert_eq!(loaded.last_autostart_boot_id.as_deref(), Some("agent-1"));
        assert_eq!(loaded.runs[&id][0].state, State::Unknown);
        // 旧版本文件没有事件字段。
        let mut legacy = raw;
        for instance in legacy["instances"].as_object_mut().unwrap().values_mut() {
            let instance = instance.as_object_mut().unwrap();
            instance.remove("events");
            instance.remove("eventState");
        }
        let loaded: Data = serde_json::from_value(legacy).unwrap();
        assert_eq!(loaded.last_host_boot_id, None);
        assert_eq!(loaded.last_autostart_boot_id, None);
        assert!(loaded.instances.values().all(|instance| {
            instance.events == EventPolicy::default() && instance.manual_stop_run_id.is_none()
        }));
    }
}
