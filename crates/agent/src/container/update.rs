//! 仅入口写节点卷根的提交点与回执。Agent 可发布请求，不能决定以初始身份执行的程序。
use super::*;
use gsm_release_package::{PinnedPackage, maintenance::*};
use std::{
    fs::File,
    os::{
        fd::AsRawFd,
        unix::fs::{OpenOptionsExt, PermissionsExt},
    },
};

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct Pair {
    pub transaction: String,
    image: String,
    generation: String,
    pub plugin: String,
    pub executor: String,
    pub request: Option<UpdateRequest>,
}

impl Pair {
    pub(super) fn from_package(
        package: &PinnedPackage,
        image: &str,
        generation: &str,
        request: Option<UpdateRequest>,
    ) -> Result<Self> {
        let component = |id: &str| {
            package
                .manifest()
                .components
                .iter()
                .find(|c| c.id == id)
                .context("签名清单缺少文件组件")
        };
        Ok(Self {
            transaction: request
                .as_ref()
                .map_or_else(|| Uuid::new_v4().to_string(), |r| r.task_id.clone()),
            image: image.into(),
            generation: generation.into(),
            plugin: component(FILE_BUNDLE[0])?
                .package_digest
                .clone()
                .context("缺少文件插件构建摘要")?,
            executor: component(FILE_BUNDLE[1])?
                .files
                .first()
                .context("缺少文件执行器载荷")?
                .sha256
                .clone(),
            request,
        })
    }
}

pub(super) struct Updates {
    dir: PathBuf,
    agent: String,
    image_binary: PathBuf,
    trusted: Vec<String>,
    uid: u32,
}

// 目录由 Agent 持有。钉住目录后再打开单个固定名称，不能跟随换名的链接或等待 FIFO。
fn input(state: &Path, dir: &str, name: &str, uid: u32) -> Result<Option<File>> {
    let open = |path: &Path, flags| match fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | flags)
        .open(path)
    {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        other => other.map(Some),
    };
    let Some(parent) = open(&state.join(dir), libc::O_DIRECTORY)? else {
        return Ok(None);
    };
    let Some(file) = open(
        &PathBuf::from(format!("/proc/self/fd/{}/{name}", parent.as_raw_fd())),
        0,
    )?
    else {
        return Ok(None);
    };
    let meta = file.metadata()?;
    ensure!(
        parent.metadata()?.uid() == uid && meta.is_file() && meta.uid() == uid && meta.nlink() == 1,
        "组合交接对象不是原管理身份的独立普通文件"
    );
    Ok(Some(file))
}

fn publish(dir: &Path, name: &str, value: &impl Serialize) -> Result<()> {
    let path = dir.join(name);
    let mut file = tempfile::NamedTempFile::new_in(dir)?;
    serde_json::to_writer(file.as_file_mut(), value)?;
    file.as_file()
        .set_permissions(fs::Permissions::from_mode(0o644))?;
    file.as_file().sync_all()?;
    file.persist(path)?;
    File::open(dir)?.sync_all()?;
    Ok(())
}

impl Updates {
    pub(super) fn open(
        state: &Path,
        options: &Options,
        binary: &Path,
        boot: &mut Bootstrap,
    ) -> Result<Self> {
        let dir = state
            .parent()
            .context("缺少节点卷")?
            .join("container-files");
        store::ensure_dir(&dir)?;
        volumes::protected(&dir, true)?;
        let agent = store::sha256_file(&std::env::current_exe()?)?;
        let trusted = match &options.file_bundle_digests {
            Some(path) => {
                volumes::protected(path, false)?;
                ensure!(
                    fs::metadata(path)?.len() <= MAX_HANDOFF_BYTES,
                    "文件组合授权配置过长"
                );
                configured_file_digests(fs::read_to_string(path)?.trim())?
            }
            None => Vec::new(),
        };
        let updates = Self {
            dir,
            agent,
            image_binary: binary.into(),
            trusted,
            uid: options.agent_uid,
        };
        let dir = &updates.dir;
        let current = dir.join("active.json");
        if current.try_exists()? {
            volumes::protected(&current, false)?;
            let prior: Pair = store::read_json(&current)?;
            ensure!(
                prior.generation == boot.generation,
                "文件组合提交代次与授权不符，请恢复原卷"
            );
            boot.previous = Some(prior.transaction.clone());
            // 上轮入口可能在写入提交点后、发回执前退出。换镜像不能把已提交的旧任务误报回退。
            if let Some(request) = prior.request.as_ref()
                && updates.request(state)?.as_ref() == Some(request)
            {
                updates.report(request, FileBundleOutcome::Applied, None)?;
            }
            if prior.image == boot.image {
                boot.pair = prior;
            }
        } else {
            ensure!(
                !state.join("container-image.json").try_exists()?,
                "缺少上一轮文件组合提交点，未重置已装构建，请恢复原节点卷"
            );
        }
        publish(
            &dir,
            UPDATER_SIGNING_REGISTRATION,
            &UpdaterSigningRegistration {
                version: 1,
                key_id: gsm_release_package::release_key_id(&build_public_key()?),
                updater_sha256: updates.agent.clone(),
            },
        )?;
        Ok(updates)
    }

    pub(super) fn executable(&self, pair: &Pair) -> Result<PathBuf> {
        let path = match &pair.request {
            None => self.image_binary.clone(),
            Some(request) => {
                request.validate()?;
                ensure!(
                    request.task_id == pair.transaction && request.file_bundle.is_some(),
                    "文件组合提交记录不完整"
                );
                self.dir.join(format!("{}.executor", request.task_id))
            }
        };
        volumes::protected(&path, false)?;
        ensure!(
            store::sha256_file(&path)? == pair.executor,
            "文件执行器实际构建与事务不符，请恢复原制品"
        );
        Ok(path)
    }

    pub(super) fn request(&self, state: &Path) -> Result<Option<UpdateRequest>> {
        let Some(file) = input(state, REQUEST_DIRECTORY, REQUEST_FILE, self.uid)? else {
            return Ok(None);
        };
        let mut data = vec![];
        file.take(MAX_HANDOFF_BYTES + 1).read_to_end(&mut data)?;
        ensure!(
            data.len() as u64 <= MAX_HANDOFF_BYTES,
            "文件组合交接超过大小限制"
        );
        let request: UpdateRequest = serde_json::from_slice(&data)?;
        request.validate()?;
        ensure!(
            request.file_bundle.is_some(),
            "容器不接受 Agent 本体维护交接"
        );
        if self
            .dir
            .join(format!("{}.json", request.task_id))
            .try_exists()?
        {
            return Ok(None);
        }
        Ok(Some(request))
    }

    pub(super) fn prepare(
        &self,
        state: &Path,
        boot: &Bootstrap,
        request: &UpdateRequest,
    ) -> Result<Pair> {
        let old = request.file_bundle.as_ref().context("缺少原文件组件基线")?;
        ensure!(
            request.expected_agent_sha256 == self.agent
                && request.expected_boot_id == boot.boot_id
                && self.trusted.contains(&request.archive_sha256),
            "Agent 已换代或整包摘要未获授权，请重新预览"
        );
        ensure!(
            old.plugin_sha256 == boot.pair.plugin
                && old.executor_sha256 == boot.pair.executor
                && old.generation == boot.generation,
            "原文件组合或授权已变化，请重新预览"
        );
        let source = input(
            state,
            "package-uploads",
            &format!("{}.archive", request.upload_id),
            self.uid,
        )?
        .context("原上传归档不存在")?;
        let mut copy = tempfile::NamedTempFile::new_in(&self.dir)?;
        let limit = crate::package_maintenance::MAX_ARCHIVE_BYTES;
        ensure!(
            io::copy(&mut source.take(limit + 1), copy.as_file_mut())? <= limit
                && store::sha256_file(copy.path())? == request.archive_sha256,
            "原归档过大或与授权摘要不符"
        );
        // 初始身份只解析已按本机授权校验过的私有副本。
        let package =
            Package::open_verified_for(copy.path(), "linux", "x86_64", &[build_public_key()?])?;
        ensure!(
            package.fingerprint() == request.archive_sha256 && file_bundle(package.manifest()),
            "需要已验签的精确 Linux 文件组合包"
        );
        package.verify_payloads()?;
        package.plugin_manifest(FILE_BUNDLE[0])?.compatibility(
            "linux",
            "x86_64",
            crate::VERSION,
            gsm_plugin_sdk::IPC_MAJOR,
        )?;
        let pair = Pair::from_package(
            &package,
            &boot.image,
            &boot.generation,
            Some(request.clone()),
        )?;
        let staged = package.stage(&[FILE_BUNDLE[1]])?;
        let mut out = tempfile::NamedTempFile::new_in(&self.dir)?;
        io::copy(
            &mut File::open(staged.path().join("bin/gsm-file-executor"))?,
            out.as_file_mut(),
        )?;
        out.as_file()
            .set_permissions(fs::Permissions::from_mode(0o700))?;
        out.as_file().sync_all()?;
        out.persist_noclobber(self.dir.join(format!("{}.executor", request.task_id)))?;
        File::open(&self.dir)?.sync_all()?;
        self.executable(&pair)?;
        Ok(pair)
    }

    pub(super) fn report(
        &self,
        request: &UpdateRequest,
        outcome: FileBundleOutcome,
        reason: Option<String>,
    ) -> Result<()> {
        let receipt = UpdateReceipt {
            task_id: request.task_id.clone(),
            archive_sha256: request.archive_sha256.clone(),
            applied: outcome == FileBundleOutcome::Applied,
            rolled_back: outcome == FileBundleOutcome::RolledBack,
            reason: reason.map(|e| e.chars().take(1000).collect()),
            file_bundle: Some(FileBundleResult {
                outcome,
                agent_restarted: matches!(
                    outcome,
                    FileBundleOutcome::Applied | FileBundleOutcome::RolledBack
                ),
            }),
        };
        ensure!(receipt.matches(request), "容器文件组合回执与原号不符");
        publish(&self.dir, &format!("{}.json", request.task_id), &receipt)
    }

    pub(super) fn commit(&self, boot: &Bootstrap) -> Result<()> {
        self.executable(&boot.pair)?;
        let policy = self.dir.join(FILE_BUNDLE_POLICY);
        if !self.trusted.is_empty() {
            let value = FileBundlePolicy {
                trusted_archive_sha256: self.trusted.clone(),
                updater_sha256: self.agent.clone(),
                node_id: boot.node.clone(),
                executor_sha256: boot.pair.executor.clone(),
                generation: boot.generation.clone(),
            };
            value.validate()?;
            publish(&self.dir, FILE_BUNDLE_POLICY, &value)?;
        } else if policy.try_exists()? {
            fs::remove_file(policy)?;
        }
        if boot.previous.as_deref() != Some(&boot.pair.transaction) {
            store::write_json(&self.dir.join("active.json"), &boot.pair)?;
        }
        Ok(())
    }
}
