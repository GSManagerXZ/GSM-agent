use crate::store;
use anyhow::{Context, Result, ensure};
use gsm_release_package::maintenance::{
    FILE_BUNDLE, FILE_BUNDLE_UNRESOLVED, FileBundleBaseline, FileBundlePolicy,
    FileBundleUnresolved, MAX_HANDOFF_BYTES, REQUEST_DIRECTORY, REQUEST_FILE, UPDATER_DIRECTORY,
    UPDATER_FILENAME, UPDATER_RESULTS_DIRECTORY, UPDATER_SIGNING_REGISTRATION, UpdateReceipt,
    UpdateRequest, UpdaterSigningRegistration,
};
use serde::de::DeserializeOwned;
use std::{
    fs::{self, File},
    io::{self, Read, Write},
    path::{Path, PathBuf},
};

pub(super) struct Handoff {
    request_dir: PathBuf,
    program: PathBuf,
    results: PathBuf,
    boot_id: String,
    agent_sha256: String,
    #[cfg(windows)]
    launcher: std::sync::Mutex<Launcher>,
}

#[cfg(windows)]
#[derive(Default)]
struct Launcher {
    child: Option<std::process::Child>,
    last_try: Option<std::time::Instant>,
}

impl Handoff {
    pub(super) fn open(
        state: &Path,
        boot_id: String,
        agent_sha256: String,
    ) -> Result<Option<Self>> {
        #[cfg(target_os = "linux")]
        if std::env::var("GSM_TERMINAL_ACTIVATION").as_deref() == Ok("container") {
            let results = state
                .parent()
                .context("缺少节点卷")?
                .join("container-files");
            let program = std::env::current_exe()?;
            protected(&results)?;
            protected(&program)?;
            return Ok(Some(Self {
                request_dir: crate::privacy::open(&state.join(REQUEST_DIRECTORY))?,
                program,
                results,
                boot_id,
                agent_sha256,
            }));
        }
        let executable = std::env::current_exe()?.canonicalize()?;
        let state = state.canonicalize()?;
        let Some(root) = state.parent() else {
            return Ok(None);
        };
        if state.file_name().and_then(|value| value.to_str()) != Some("state")
            || executable.parent() != Some(root.join("bin").as_path())
        {
            return Ok(None);
        }
        let management = root.join(UPDATER_DIRECTORY);
        let program = management.join(UPDATER_FILENAME);
        let results = management.join(UPDATER_RESULTS_DIRECTORY);
        if !program.try_exists()? || !results.try_exists()? {
            return Ok(None);
        }
        for dir in [root, &management, &results] {
            store::check_dir(dir)?;
            protected(dir)?;
        }
        store::check_file(&program)?;
        protected(&program)?;
        let request_dir = crate::privacy::open(&state.join(REQUEST_DIRECTORY))?;
        Ok(Some(Self {
            request_dir,
            program,
            results,
            boot_id,
            agent_sha256,
            #[cfg(windows)]
            launcher: Default::default(),
        }))
    }

    pub(super) fn is_pending(&self) -> bool {
        !matches!(fs::symlink_metadata(self.request_path()), Err(error) if error.kind() == io::ErrorKind::NotFound)
    }

    fn request_path(&self) -> PathBuf {
        self.request_dir.join(REQUEST_FILE)
    }

    pub(super) fn request(&self) -> Result<Option<UpdateRequest>> {
        let request = read_small::<UpdateRequest>(&self.request_path())?;
        if let Some(request) = &request {
            request.validate()?;
        }
        Ok(request)
    }

    pub(super) fn receipt(&self, request: &UpdateRequest) -> Result<Option<UpdateReceipt>> {
        let path = self.results.join(format!("{}.json", request.task_id));
        if !path.try_exists()? {
            return Ok(None);
        }
        protected(&path)?;
        let receipt = read_small::<UpdateReceipt>(&path)?.context("更新回执在核验期间消失")?;
        ensure!(receipt.matches(request), "更新执行器回执与原任务不匹配");
        Ok(Some(receipt))
    }

    pub(super) fn unresolved_file_bundle(&self, request: &UpdateRequest) -> Result<bool> {
        let path = self.results.join(FILE_BUNDLE_UNRESOLVED);
        if request.file_bundle.is_none() || !path.try_exists()? {
            return Ok(false);
        }
        protected(&path)?;
        let marker: Option<FileBundleUnresolved> = read_small(&path)?;
        Ok(marker.is_some_and(|value| {
            value.task_id == request.task_id && value.archive_sha256 == request.archive_sha256
        }))
    }

    pub(super) fn file_bundle_policy(&self) -> Result<Option<FileBundlePolicy>> {
        #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
        return Ok(None);
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        {
            let path = self
                .results
                .join(gsm_release_package::maintenance::FILE_BUNDLE_POLICY);
            protected(&self.results)?;
            if !path.try_exists()? {
                return Ok(None);
            }
            protected(&path)?;
            protected(&self.program)?;
            let policy: FileBundlePolicy = read_small(&path)?.context("文件组合维护登记消失")?;
            policy.validate()?;
            ensure!(
                store::sha256_file(&self.program)? == policy.updater_sha256,
                "已部署的更新器与文件组合能力登记不匹配"
            );
            let node = &policy.node_id;
            #[derive(serde::Deserialize)]
            struct Grant {
                generation: String,
            }
            let grant_dir = Path::new("/etc/gsm/file-manager");
            protected(grant_dir)?;
            let grant = grant_dir.join(format!("{node}.json"));
            protected(&grant)?;
            let grant: Grant = read_small(&grant)?.context("现有文件授权未登记")?;
            ensure!(
                grant.generation == policy.generation,
                "文件授权代次与维护登记不匹配"
            );
            Ok(Some(policy))
        }
    }

    pub(super) fn require_signing_updater(&self) -> Result<()> {
        let key = gsm_release_package::build_public_key()?;
        let path = self.results.join(UPDATER_SIGNING_REGISTRATION);
        let registration = read_small::<UpdaterSigningRegistration>(&path)?
            .context("尚未部署同批强制验签的独立更新器")?;
        protected(&path)?;
        protected(&self.program)?;
        registration.confirm(
            &gsm_release_package::release_key_id(&key),
            &store::sha256_file(&self.program)?,
        )
    }

    pub(super) fn publish(
        &self,
        task_id: String,
        upload_id: String,
        archive_sha256: String,
        file_bundle: Option<FileBundleBaseline>,
    ) -> Result<()> {
        self.require_signing_updater()?;
        let request = UpdateRequest {
            task_id,
            upload_id,
            archive_sha256,
            component_ids: if file_bundle.is_some() {
                FILE_BUNDLE.map(str::to_owned).to_vec()
            } else {
                vec!["gsm-agent".into()]
            },
            expected_agent_sha256: self.agent_sha256.clone(),
            expected_boot_id: self.boot_id.clone(),
            file_bundle,
        };
        request.validate()?;
        let mut staged = tempfile::NamedTempFile::new_in(&self.request_dir)?;
        serde_json::to_writer(staged.as_file_mut(), &request)?;
        staged.write_all(b"\n")?;
        staged.as_file().sync_all()?;
        staged
            .persist_noclobber(self.request_path())
            .context("已有更新交接或无法发布请求")?;
        #[cfg(unix)]
        {
            // 发布已可见，不能把事后的目录刷新错误当作没有提交。
            let _ = File::open(&self.request_dir).and_then(|dir| dir.sync_all());
        }
        Ok(())
    }

    pub(super) fn notify(&self) -> Result<()> {
        // Linux 只通过安装器已经登记且不受 Worker 控制的 systemd 路径单元交接。
        #[cfg(windows)]
        {
            use std::{
                os::windows::process::CommandExt,
                time::{Duration, Instant},
            };
            use windows_sys::Win32::System::Threading::{
                CREATE_NEW_PROCESS_GROUP, DETACHED_PROCESS,
            };
            let mut launcher = self.launcher.lock().expect("更新器启动状态锁中毒");
            if let Some(child) = launcher.child.as_mut() {
                if child.try_wait()?.is_none() {
                    return Ok(());
                }
                launcher.child.take();
            }
            if launcher
                .last_try
                .is_some_and(|at| at.elapsed() < Duration::from_secs(20))
            {
                return Ok(());
            }
            launcher.last_try = Some(Instant::now());
            self.require_signing_updater()?;
            store::check_file(&self.program)?;
            protected(&self.program)?;
            // updater 不属于 Agent 或 Runner 的 Job。保留宿主外部 Job 的 OS 管理约束，
            // 不用 CREATE_BREAKAWAY（有外部 Job 时可直接导致 Access Denied）。
            launcher.child = Some(
                std::process::Command::new(&self.program)
                    .arg(gsm_release_package::maintenance::UPDATER_COMMAND)
                    .creation_flags(CREATE_NEW_PROCESS_GROUP | DETACHED_PROCESS)
                    .stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .spawn()
                    .context("无法启动独立更新执行器；可从本机安装入口恢复")?,
            );
        }
        #[cfg(not(windows))]
        let _ = &self.program;
        Ok(())
    }

    pub(super) fn acknowledge(&self, request: &UpdateRequest) -> Result<()> {
        if self.request()?.as_ref() == Some(request) {
            fs::remove_file(self.request_path())?;
        }
        Ok(())
    }
}

pub(super) fn pending_request(state: &Path) -> Result<Option<UpdateRequest>> {
    let dir = state.join(REQUEST_DIRECTORY);
    match fs::symlink_metadata(&dir) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        result => {
            result?;
        }
    }
    store::check_dir(&dir)?;
    let Some(request) = read_small::<UpdateRequest>(&dir.join(REQUEST_FILE))? else {
        return Ok(None);
    };
    request.validate()?;
    Ok(Some(request))
}

fn read_small<T: DeserializeOwned>(path: &Path) -> Result<Option<T>> {
    match fs::symlink_metadata(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        result => {
            result?;
        }
    }
    store::check_file(path)?;
    let mut bytes = Vec::new();
    File::open(path)?
        .take(MAX_HANDOFF_BYTES + 1)
        .read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() as u64 <= MAX_HANDOFF_BYTES,
        "包维护交接记录超出大小限制"
    );
    serde_json::from_slice(&bytes)
        .map(Some)
        .context("包维护交接记录无法解析")
}

fn protected(path: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let meta = fs::symlink_metadata(path)?;
        ensure!(
            !meta.file_type().is_symlink() && meta.uid() == 0 && meta.mode() & 0o022 == 0,
            "独立包更新器登记不受管理员保护"
        );
    }
    #[cfg(windows)]
    let _ = path;
    Ok(())
}
