//! 仅为已认领的 Minecraft 安装任务发布一个已校验文件；不接受外部挂载或命令。
use super::*;
use crate::reconcile::WriterIdentity;
use gsm_steam_maintenance::{
    object_id,
    protocol::{self, CheckRequest, MinecraftCheck},
};
use sha2::{Digest, Sha256};
use std::{
    ffi::CString,
    os::unix::{
        ffi::OsStrExt,
        io::{AsRawFd, FromRawFd},
    },
};

const PROGRAM: &str = include_str!("publish_mod.pl");
const INPUT: &str = "/tmp/gsm-mod.jar";

fn fd(file: &File) -> String {
    format!("/proc/{}/fd/{}", std::process::id(), file.as_raw_fd())
}

// 父目录路径不经过链接；子目录必须就在该挂载，不能是另一个宿主绑定。
fn pin(parent: Option<&File>, path: &Path, directory: bool) -> Result<File> {
    // open_how 为内核的整数字段结构，保留位必须清零。
    let mut how: libc::open_how = unsafe { std::mem::zeroed() };
    how.flags =
        (libc::O_CLOEXEC | libc::O_NONBLOCK | if directory { libc::O_DIRECTORY } else { 0 }) as u64;
    how.resolve = libc::RESOLVE_NO_SYMLINKS;
    if parent.is_some() {
        how.resolve |= libc::RESOLVE_BENEATH | libc::RESOLVE_NO_XDEV;
    }
    let path = CString::new(path.as_os_str().as_bytes())?;
    let raw = unsafe {
        libc::syscall(
            libc::SYS_openat2,
            parent.map_or(libc::AT_FDCWD, AsRawFd::as_raw_fd),
            path.as_ptr(),
            &how,
            size_of::<libc::open_how>(),
        )
    };
    if raw < 0 {
        return Err(std::io::Error::last_os_error()).context("无法固定发布对象");
    }
    Ok(unsafe { File::from_raw_fd(raw as i32) })
}

fn denied(dir: &File) -> bool {
    let result = unsafe {
        libc::syscall(
            libc::SYS_faccessat2,
            dir.as_raw_fd(),
            c"".as_ptr(),
            libc::W_OK,
            libc::AT_EMPTY_PATH | libc::AT_EACCESS,
        )
    };
    result < 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::EACCES)
}

fn valid_name(name: &str) -> bool {
    (5..=255).contains(&name.len())
        && name.to_ascii_lowercase().ends_with(".jar")
        && !name.contains(['/', '\\', ':', '?', '*', '"', '<', '>', '|'])
        && !name.chars().any(char::is_control)
}

pub(super) struct Writer {
    _claim: File,
    check: CheckRequest,
    root: Scope,
    folder: Scope,
    dir: File,
    src: File,
    staging: PathBuf,
    name: String,
    sha: String,
    size: u64,
    user: String,
}

/// 原任务、实例与（如有）部署记录的核对结论；`check` 在发布前后都要复查。
struct Authorized {
    root: Scope,
    folder: Scope,
    child: &'static str,
    check: CheckRequest,
}

/// 十种加载器的安装子目录（容器内 `/data/<child>`），与 `deployment.run` 的部署核心无关。
fn loader_folder(core: &str) -> Option<&'static str> {
    protocol::mod_folder(core)
}

/// 只读取任务记录和（如有）部署记录；实例定义、停止状态与镜像由返回的检查请求核对。
/// 不触碰发布目录，所以无论 Worker 能否直接写入都先得出同一结论。
fn authorize(service: &Service, req: &Run, task: &Value) -> Result<Authorized> {
    let data = service.store.node_state().join("minecraft-deployment-data");
    let target = &task["target"];
    let pending = &task["writer"];
    let candidate = &pending["candidate"];
    ensure!(
        task["taskId"] == json!(req.task_id)
            && task["proof"].is_null()
            && task["alreadyInstalled"] == false
            && task["tempId"].is_null()
            && pending["nonce"] == json!(req.nonce)
            && pending["review"] == false
            && candidate["taskId"] == json!(req.task_id)
            && target["mode"] == "docker"
            && target["directory"] == json!(req.directory),
        "发布请求不对应原任务"
    );
    let root: Scope = serde_json::from_value(task["root"].clone())?;
    let folder: Scope = serde_json::from_value(task["folder"].clone())?;
    let child = loader_folder(target["core"].as_str().context("原任务缺少加载器")?)
        .context("无法确定原加载器的安装目录")?;
    let instance = serde_json::from_value::<Uuid>(target["instanceId"].clone())?;
    let revision = Some(serde_json::from_value::<String>(
        target["revision"].clone(),
    )?);
    let minecraft = match target.get("deploymentTaskId") {
        // 原部署绑定：记录、回执、镜像和 Java 主版本都要对应原任务。
        Some(binding) => {
            let deployment: Uuid =
                serde_json::from_value(binding.clone()).context("原任务的部署任务标识无效")?;
            let key = hex::encode(Sha256::digest(req.directory.as_os_str().as_bytes()));
            let record = read_json::<Value>(
                &data.join("deployments").join(format!("{key}.json")),
                262144,
            )?
            .context("缺少原部署记录")?;
            ensure!(
                record["taskId"].is_string()
                    && record["taskId"] == json!(deployment)
                    && record["status"] == "deployed"
                    && record["eula"] == "accepted"
                    && ["directory", "minecraftVersion", "core", "build"]
                        .iter()
                        .all(|k| record[*k].is_string() && record[*k] == target[*k])
                    && record["javaMajor"].as_u64() == req.java_major.map(u64::from)
                    && record["runtime"]
                        == json!({"kind":"image","engineId":req.engine_id,"expectedImageId":req.expected_image_id}),
                "部署任务、版本或镜像不符"
            );
            let mut argv: Vec<String> =
                serde_json::from_value(record["template"]["input"]["config"]["args"].clone())?;
            ensure!(!argv.is_empty(), "缺少容器启动定义");
            Some(MinecraftCheck {
                mode: "docker".into(),
                program: Some(argv.remove(0)),
                args: Some(argv),
                environment_id: None,
                engine_id: Some(req.engine_id.clone()),
                folder: None,
            })
        }
        // 没有本节点部署记录：请求不能指定 Java 主版本，也不核对启动参数；
        // 实例定义、停止状态和“镜像就是该实例容器的镜像”由维护检查按实例核对。
        None => {
            ensure!(
                req.java_major.is_none(),
                "没有部署记录的发布不能指定 Java 主版本"
            );
            Some(MinecraftCheck::mode_only("docker", child))
        }
    };
    Ok(Authorized {
        root,
        folder,
        child,
        check: CheckRequest {
            task_id: req.task_id,
            instance_id: Some(instance),
            revision,
            minecraft,
        },
    })
}

impl Writer {
    pub(super) async fn open(service: &Service, req: &Run) -> Result<Self> {
        let node = service.store.node_state();
        let data = node.join("minecraft-deployment-data");
        let staging = data.join("staging").join(req.task_id.to_string());
        let claim_path = staging.join("mc-helper-publish");
        let claim = secure_open(&claim_path, false)?;
        claim.try_lock().context("发布认领正在使用")?;
        // 迟到调用即使先打开了文件，拿锁后也必须重新核实它没有被原任务撤销。
        ensure!(
            object_id(Path::new(&fd(&claim)))? == object_id(&claim_path)?
                && fs::canonicalize(&staging)? == staging,
            "发布认领已撤销"
        );
        let task = read_json::<Value>(
            &data.join("mods").join(format!("task-{}.json", req.task_id)),
            262144,
        )?
        .context("原安装任务缺失")?;
        let candidate = &task["writer"]["candidate"];
        let Authorized {
            root,
            folder,
            child,
            check,
        } = authorize(service, req, &task)?;

        let socket = fs::canonicalize(&service.socket)?;
        ensure!(
            root.path() == req.directory
                && folder.path() == req.directory.join(child)
                && !root.overlaps(&Scope::capture(node)?)
                && !socket.starts_with(root.path()),
            "目录与原部署不符或会暴露节点私有数据"
        );
        let base = pin(None, root.path(), true)?;
        let dir = pin(Some(&base), Path::new(child), true)?;
        ensure!(
            task["root"]["leaf"] == object_id(Path::new(&fd(&base)))?
                && task["folder"]["leaf"] == object_id(Path::new(&fd(&dir)))?,
            "实际绑定与原任务目录句柄不符"
        );
        let meta = dir.metadata()?;
        ensure!(denied(&dir), "未确认 Worker 对该目录的写入权限被拒绝");
        let src = pin(None, &staging.join("mod.jar"), false)?;
        let input = src.metadata()?;
        let name = candidate["name"]
            .as_str()
            .filter(|name| valid_name(name))
            .context("不是单个 JAR 文件名")?
            .to_owned();
        let sha = candidate["sha256"]
            .as_str()
            .filter(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()))
            .context("无效的发布摘要")?
            .to_owned();
        ensure!(
            input.is_file()
                && input.nlink() == 1
                && input.uid() == unsafe { libc::geteuid() }
                && input.mode() & 0o7777 == 0o444
                && (1..=256 * 1024 * 1024).contains(&input.len())
                && task["writer"]["size"].as_u64() == Some(input.len())
                && candidate["identity"] == object_id(Path::new(&fd(&src)))?,
            "本任务只读 JAR 身份或权限不符"
        );
        let writer = Self {
            _claim: claim,
            check,
            root,
            folder,
            dir,
            src,
            staging,
            name,
            sha,
            size: input.len(),
            user: format!("{}:{}", meta.uid(), meta.gid()),
        };
        writer.verify(service, req).await?;
        writer.receipt(req, "prepared", None)?;
        Ok(writer)
    }

    pub(super) async fn verify(&self, service: &Service, req: &Run) -> Result<()> {
        service
            .check_mounts(
                self.check.clone(),
                Some(WriterIdentity {
                    image: &req.expected_image_id,
                    user: &self.user,
                }),
            )
            .await
            .map_err(|e| anyhow::anyhow!("{}", e.message))?;
        let leases = Store::new(service.store.node_state()).lock()?;
        let lease = leases.get(req.task_id).context("原任务占用已释放")?;
        ensure!(
            lease.scope == self.root && lease.instance == self.check.instance_id,
            "原任务未认领实例目录"
        );
        let d = self.dir.metadata()?;
        let base = pin(None, self.root.path(), true)?;
        let current = pin(
            Some(&base),
            Path::new(self.folder.path().file_name().context("模组目录缺失")?),
            true,
        )?;
        let source = pin(None, &self.staging.join("mod.jar"), false)?;
        ensure!(
            Scope::capture(self.root.path())? == self.root
                && Scope::capture(self.folder.path())? == self.folder
                && Scope::capture(Path::new(&fd(&self.dir)))? == self.folder
                && object_id(Path::new(&fd(&current)))? == object_id(Path::new(&fd(&self.dir)))?
                && self.user == format!("{}:{}", d.uid(), d.gid())
                && object_id(Path::new(&fd(&source)))? == object_id(Path::new(&fd(&self.src)))?,
            "绑定目录或暂存身份已变更"
        );
        Ok(())
    }

    pub(super) fn wire(&self, req: &Run, labels: BTreeMap<String, String>) -> Result<Value> {
        let d = self.dir.metadata()?;
        let s = self.src.metadata()?;
        Ok(
            json!({"Image":req.expected_image_id,"Labels":labels,"User":self.user,"WorkingDir":"/",
            "Env":["LD_PRELOAD=","LD_LIBRARY_PATH=","LD_AUDIT="],
            "Entrypoint":["/usr/bin/env","-i","/usr/bin/perl"],"Cmd":["-f","-e",PROGRAM.replace("\r\n","\n"),"--",format!("{}:{}:{}",d.dev(),d.ino(),self.user),format!("{}:{}:{}:{}",s.dev(),s.ino(),s.uid(),s.gid()),self.size.to_string(),self.sha,self.name],
            "Tty":true,"OpenStdin":true,"StdinOnce":true,"Healthcheck":{"Test":["NONE"]},
            "HostConfig":{"AutoRemove":false,"LogConfig":{"Type":"none"},"ReadonlyRootfs":true,"NetworkMode":"none",
                "CapDrop":["ALL"],"SecurityOpt":["no-new-privileges"],"Mounts":[
                    {"Type":"bind","Source":self.folder.path(),"Target":"/data","ReadOnly":false,"BindOptions":{"NonRecursive":true,"Propagation":"rprivate"}},
                    {"Type":"bind","Source":self.staging.join("mod.jar"),"Target":INPUT,"ReadOnly":true,"BindOptions":{"NonRecursive":true,"Propagation":"rprivate"}}
                ]}}),
        )
    }

    pub(super) fn inspect(&self, container: &ContainerInspect) -> Result<()> {
        let mounts = container.mounts.as_deref().unwrap_or_default();
        ensure!(
            container.isolated
                && container.user.as_ref() == Some(&self.user)
                && container.network_mode == "none"
                && mounts.len() == 2
                && [
                    (self.folder.path().to_owned(), "/data", true),
                    (self.staging.join("mod.jar"), INPUT, false)
                ]
                .iter()
                .all(|(source, dest, rw)| mounts.iter().any(|m| m.kind == "bind"
                    && m.destination == *dest
                    && m.source.as_deref().map(Path::new) == Some(source.as_path())
                    && m.propagation.as_deref() == Some("rprivate")
                    && m.writable == Some(*rw))),
            "隔离策略或容器实际挂载不符"
        );
        Ok(())
    }

    fn receipt(&self, req: &Run, status: &str, identity: Option<String>) -> Result<()> {
        atomic(
            &self.staging,
            &self.staging.join("publication.json"),
            &serde_json::to_vec(
                &json!({"taskId":req.task_id,"nonce":req.nonce,"status":status,"identity":identity}),
            )?,
        )
    }

    pub(super) async fn authorize(
        &self,
        service: &Service,
        req: &Run,
        attach: &mut (impl AsyncReadExt + AsyncWriteExt + Unpin),
    ) -> Result<Option<u64>> {
        let mut line = Vec::new();
        while line.len() < 40 {
            let mut byte = [0];
            if attach.read(&mut byte).await? == 0 {
                return Ok(None);
            }
            if byte[0] == b'\n' {
                break;
            }
            line.push(byte[0]);
        }
        let ino = std::str::from_utf8(&line)?
            .trim_end_matches('\r')
            .strip_prefix("ready:")
            .context("未收到匿名文件身份")?
            .parse::<u64>()?;
        self.verify(service, req).await?;
        // 意图先落盘；此后取消、退出异常或回执丢失都不能仅凭文件名推断成败。
        self.receipt(req, "committing", None)?;
        attach.write_all(b"commit\n").await?;
        Ok(Some(ino))
    }

    pub(super) fn finish(&self, req: &Run, ino: u64, exit: i64) -> Result<()> {
        if exit == 73 {
            return self.receipt(req, "rejected", None);
        }
        if exit != 0 {
            return Ok(());
        }
        let file = pin(Some(&self.dir), Path::new(&self.name), false)?;
        let m = file.metadata()?;
        ensure!(
            m.is_file()
                && m.ino() == ino
                && m.dev() == self.dir.metadata()?.dev()
                && m.len() == self.size,
            "容器提交后文件身份已改变"
        );
        self.receipt(req, "published", Some(object_id(Path::new(&fd(&file)))?))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        io::{BufRead, BufReader, Write},
        os::unix::fs::{PermissionsExt, symlink},
        process::{Command, Stdio},
        sync::{
            Arc, Mutex,
            atomic::{AtomicUsize, Ordering},
        },
    };

    #[test]
    fn fixed_writer_is_pinned_offline_and_never_overwrites() -> Result<()> {
        let work = tempfile::tempdir()?;
        let base = work.path();
        let target = base.join("data");
        let source = base.join("tmp/gsm-mod.jar");
        fs::create_dir(&target)?;
        fs::create_dir(source.parent().unwrap())?;
        fs::write(&source, b"fixture")?;
        fs::set_permissions(&source, fs::Permissions::from_mode(0o444))?;
        let req = Run {
            task_id: Uuid::new_v4(),
            nonce: Uuid::new_v4(),
            engine_id: "test".into(),
            expected_image_id: format!("sha256:{}", "1".repeat(64)),
            directory: base.into(),
            java_major: Some(21),
            stage: Stage::PublishMod,
            timeout_seconds: 120,
        };
        let root = Scope::capture(base)?;
        let d = fs::metadata(&target)?;
        let writer = Writer {
            _claim: File::open(&source)?,
            check: CheckRequest {
                task_id: req.task_id,
                instance_id: None,
                revision: None,
                minecraft: None,
            },
            root,
            folder: Scope::capture(&target)?,
            dir: pin(None, &target, true)?,
            src: pin(None, &source, false)?,
            staging: base.into(),
            name: "-a $(echo 'test').jar".into(),
            sha: hex::encode(Sha256::digest(b"fixture")),
            size: 7,
            user: format!("{}:{}", d.uid(), d.gid()),
        };
        let wire = writer.wire(&req, BTreeMap::new())?;
        let host = &wire["HostConfig"];
        assert_eq!(host["NetworkMode"], "none");
        assert_eq!(host["ReadonlyRootfs"], true);
        assert_eq!(host["CapDrop"], json!(["ALL"]));
        assert_eq!(host["SecurityOpt"], json!(["no-new-privileges"]));
        assert_eq!(host["Mounts"].as_array().unwrap().len(), 2);
        assert_eq!(host["Mounts"][0]["Source"], json!(target));
        assert_eq!(host["Mounts"][0]["ReadOnly"], false);
        assert_eq!(host["Mounts"][1]["Source"], json!(base.join("mod.jar")));
        for mount in host["Mounts"].as_array().unwrap() {
            assert_eq!(
                mount["BindOptions"],
                json!({"NonRecursive":true,"Propagation":"rprivate"})
            );
        }
        assert_eq!(host["Mounts"][1]["ReadOnly"], true);
        assert!(valid_name(&writer.name));
        assert!(!valid_name("../mod.jar"));
        let argv: Vec<String> = serde_json::from_value(wire["Entrypoint"].clone())?;
        let args: Vec<String> = serde_json::from_value(wire["Cmd"].clone())?;
        let run = || {
            Command::new(&argv[0])
                .args(&argv[1..])
                .args(&args)
                .current_dir(base)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
        };
        let dest = target.join(&writer.name);
        // 在握手与提交之间创建冲突文件，取消、冲突、成功各走一遍真实固定程序。
        for action in ["cancel", "collision", "commit"] {
            let mut child = run()?;
            let mut line = String::new();
            BufReader::new(child.stdout.take().unwrap()).read_line(&mut line)?;
            assert!(line.starts_with("ready:"), "未收到对账身份：{line}");
            if action == "collision" {
                fs::write(&dest, b"original")?;
            }
            writeln!(
                child.stdin.take().unwrap(),
                "{}",
                if action == "cancel" {
                    "cancel"
                } else {
                    "commit"
                }
            )?;
            let exit = child.wait()?.code();
            match action {
                "cancel" => {
                    assert_eq!(exit, Some(72));
                    assert!(!dest.exists());
                }
                "collision" => {
                    assert_eq!(exit, Some(73));
                    assert_eq!(fs::read(&dest)?, b"original");
                    fs::remove_file(&dest)?;
                }
                _ => {
                    assert_eq!(exit, Some(0));
                    assert_eq!(fs::read(&dest)?, b"fixture");
                }
            }
        }
        fs::set_permissions(&source, fs::Permissions::from_mode(0o600))?;
        fs::write(&source, b"changed")?;
        fs::set_permissions(&source, fs::Permissions::from_mode(0o444))?;
        assert_eq!(run()?.wait()?.code(), Some(72));
        let original = base.join("original");
        fs::rename(&target, &original)?;
        fs::create_dir(&target)?;
        assert_eq!(run()?.wait()?.code(), Some(70));
        assert!(!dest.exists());
        assert_eq!(
            object_id(Path::new(&fd(&writer.dir)))?,
            object_id(&original)?
        );
        let other = base.join("other");
        symlink(&target, &other)?;
        assert!(pin(None, &other, true).is_err());
        Ok(())
    }

    #[test]
    fn every_supported_loader_has_one_folder_and_unknown_loaders_are_refused() {
        for (loader, folder) in protocol::MOD_FOLDERS {
            assert_eq!(loader_folder(loader), Some(folder), "{loader}");
        }
        for unknown in ["vanilla", "quilt", "Paper", "", "plugins"] {
            assert_eq!(loader_folder(unknown), None, "{unknown}");
        }
    }

    /// 最小 Engine 夹具：只应答维护检查需要的探测、标签筛选、容器检查和镜像元数据。
    struct EngineFixture {
        service: Service,
        instance: Uuid,
        _state: tempfile::TempDir,
        server: tokio::task::JoinHandle<()>,
        mode: Arc<AtomicUsize>,
        policy: Arc<Mutex<ImagePolicy>>,
        /// 实例目录属主，即受管发布的身份 `uid:gid`；随运行测试的用户变化，不假定 root。
        owner: String,
    }

    /// 原容器的运行用户与它所用镜像的元数据，逐个用例按需修改。
    #[derive(Clone)]
    struct ImagePolicy {
        container_user: String,
        image_user: String,
        architecture: String,
        volumes: Value,
    }

    const HEALTHY: usize = 0;
    const RUNNING: usize = 1;
    const OTHER_IMAGE: usize = 2;
    const OTHER_SOURCE: usize = 3;
    const REMOVED: usize = 4;
    /// 原容器多出一个镜像 VOLUME 生成的匿名卷，挂在加载器目录上。
    const ANONYMOUS_VOLUME: usize = 5;

    async fn engine_fixture(game: &Path, config: Value) -> anyhow::Result<EngineFixture> {
        use crate::model::{Binding, EngineBinding, Entry, Instance, State};
        use crate::reconcile::{digest, labels};
        use std::os::unix::fs::PermissionsExt;
        use tokio::{
            io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
            net::UnixListener,
        };
        let state = tempfile::tempdir()?;
        let node = Uuid::new_v4();
        let identity = state.path().join("node-identity.json");
        fs::write(&identity, json!({"nodeId":node}).to_string())?;
        fs::set_permissions(&identity, fs::Permissions::from_mode(0o600))?;
        let socket = state.path().join("engine.sock");
        let listener = UnixListener::bind(&socket)?;
        let service = Service::new(
            state.path(),
            &crate::model::Settings {
                socket_path: socket.clone(),
            },
        )?;
        let id = Uuid::new_v4();
        let config: crate::model::Config = serde_json::from_value(config)?;
        let cid = "b".repeat(64);
        let binding = Binding {
            nonce: Uuid::new_v4(),
            digest: digest(&config)?,
            container_id: Some(cid.clone()),
            resource_unverified: false,
        };
        {
            let guard = service.store.lock()?;
            let mut data = guard.read()?;
            data.engine = Some(EngineBinding {
                socket_path: socket.clone(),
                id: "fixture-engine".into(),
            });
            data.instances.insert(
                id,
                Entry {
                    instance: Instance {
                        instance_id: id,
                        name: "manual".into(),
                        revision: 3,
                        state: State::Stopped,
                        config: config.clone(),
                        run: None,
                        error: None,
                    },
                    binding: Some(binding.clone()),
                    history: Default::default(),
                    events: Default::default(),
                    event_state: Default::default(),
                    manual_stop_run_id: None,
                    last_handled_crash_run_id: None,
                },
            );
            guard.write(&data)?;
        }
        use std::os::unix::fs::MetadataExt;
        let meta = fs::metadata(&game)?;
        let owner = format!("{}:{}", meta.uid(), meta.gid());
        let mode = Arc::new(AtomicUsize::new(HEALTHY));
        let seen = mode.clone();
        // 原容器默认就以实例目录属主运行：发布身份与之一致是各用例的基线。
        let policy = Arc::new(Mutex::new(ImagePolicy {
            container_user: owner.clone(),
            image_user: owner.clone(),
            architecture: "amd64".into(),
            volumes: json!({}),
        }));
        let observed_policy = policy.clone();
        let expected = labels(node, id, &binding);
        let image = format!("sha256:{}", "c".repeat(64));
        let other = state.path().join("elsewhere");
        fs::create_dir(&other)?;
        let game = game.to_owned();
        let server = tokio::spawn(async move {
            loop {
                let (io, _) = listener.accept().await.unwrap();
                let mut reader = BufReader::new(io);
                let mut line = String::new();
                reader.read_line(&mut line).await.unwrap();
                let path = line.split_whitespace().nth(1).unwrap().to_owned();
                let mut length = 0;
                loop {
                    line.clear();
                    reader.read_line(&mut line).await.unwrap();
                    if line.trim().is_empty() {
                        break;
                    }
                    if let Some((key, len)) = line.split_once(':')
                        && key.eq_ignore_ascii_case("content-length")
                    {
                        length = len.trim().parse().unwrap();
                    }
                }
                reader.read_exact(&mut vec![0; length]).await.unwrap();
                let mode = seen.load(Ordering::Relaxed);
                let policy = observed_policy.lock().unwrap().clone();
                let (status, api, body) = match path.as_str() {
                    "/_ping" => ("200 OK", "API-Version: 1.44\r\n", "OK".into()),
                    "/version" => ("200 OK", "", json!({"Version":"fixture","ApiVersion":"1.44","MinAPIVersion":"1.43","Os":"linux"}).to_string()),
                    "/v1.44/info" => ("200 OK", "", json!({"ID":"fixture-engine","OSType":"linux","ServerVersion":"fixture"}).to_string()),
                    s if s.contains("/containers/json?") => {
                        let list = if mode == REMOVED { json!([]) } else { json!([{"Id":cid,"Labels":expected}]) };
                        ("200 OK", "", list.to_string())
                    }
                    s if s.starts_with("/v1.44/images/") && s.ends_with("/json") => {
                        let metadata = json!({"Id":image,"Os":"linux","Architecture":policy.architecture,
                            "Config":{"User":policy.image_user,"Volumes":policy.volumes}});
                        ("200 OK", "", metadata.to_string())
                    }
                    s if s.ends_with("/json") => {
                        if mode == REMOVED {
                            ("404 Not Found", "", json!({"message":"no such container"}).to_string())
                        } else {
                            let running = mode == RUNNING;
                            let mut mounts = vec![json!({"Type":"bind","Source":if mode == OTHER_SOURCE { &other } else { &game },
                                "Destination":"/data","RW":true,"Propagation":"rprivate"})];
                            if mode == ANONYMOUS_VOLUME {
                                mounts.push(json!({"Type":"volume","Name":"anonymous","Source":"/var/lib/docker/volumes/anonymous/_data",
                                    "Destination":"/data/plugins","RW":true}));
                            }
                            let info = json!({"Id":cid,
                                "Image":if mode == OTHER_IMAGE { format!("sha256:{}", "d".repeat(64)) } else { image.clone() },
                                "Config":{"Labels":expected,"Tty":true,"OpenStdin":true,"StdinOnce":false,"User":policy.container_user},
                                "HostConfig":{"AutoRemove":false},
                                "Mounts":mounts,
                                "State":{"Status":if running {"running"} else {"exited"},"Running":running,"Restarting":false,
                                    "Paused":false,"Dead":false,"OOMKilled":false,"ExitCode":0,"Error":"",
                                    "StartedAt":"2026-12-06T00:00:00Z","FinishedAt":"2026-12-06T01:00:00Z"}});
                            ("200 OK", "", info.to_string())
                        }
                    }
                    _ => panic!("unexpected mock HTTP path {path}"),
                };
                reader
                    .get_mut()
                    .write_all(
                        format!(
                            "HTTP/1.1 {status}\r\n{api}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        )
                        .as_bytes(),
                    )
                    .await
                    .unwrap();
            }
        });
        Ok(EngineFixture {
            service,
            instance: id,
            _state: state,
            server,
            mode,
            policy,
            owner,
        })
    }

    #[tokio::test]
    async fn standalone_publication_follows_the_instance_definition_without_a_record()
    -> anyhow::Result<()> {
        let work = tempfile::tempdir()?;
        let game = work.path().join("game with spaces");
        let plugins = game.join("plugins");
        fs::create_dir_all(&plugins)?;
        let definition = json!({"mode":"docker","image":"ghcr.io/example/purpur:latest",
            "args":["java","-jar","purpur.jar"],"workingDir":"/data",
            "mounts":[{"source":game,"target":"/data"}]});
        let fixture = engine_fixture(&game, definition).await?;
        let service = &fixture.service;
        let state = service.store.node_state();
        let id = fixture.instance;
        let (task, nonce) = (Uuid::new_v4(), Uuid::new_v4());
        let data = state.join("minecraft-deployment-data");
        let (mods, deployments) = (data.join("mods"), data.join("deployments"));
        fs::create_dir_all(&mods)?;
        fs::create_dir_all(&deployments)?;
        let scope = Scope::capture(&game)?;
        gsm_steam_maintenance::Store::new(state)
            .lock()?
            .claim(gsm_steam_maintenance::Lease {
                task,
                instance: Some(id),
                scope: scope.clone(),
            })?;
        let image = format!("sha256:{}", "c".repeat(64));
        let run = |java_major: Option<u32>, image: &str| Run {
            task_id: task,
            nonce,
            engine_id: "fixture-engine".into(),
            expected_image_id: image.to_owned(),
            directory: game.clone(),
            java_major,
            stage: Stage::PublishMod,
            timeout_seconds: 120,
        };
        let mut journal = json!({"taskId":task,"requestId":"r",
            "target":{"instanceId":id,"revision":"3","mode":"docker","directory":game,"core":"purpur",
                "minecraftVersion":"1.21.1","build":"42"},
            "root":scope,"folder":Scope::capture(&plugins)?,"tempId":null,"proof":null,"alreadyInstalled":false,
            "writer":{"nonce":nonce,"candidate":{"taskId":task,"name":"a-plugin.jar","sha256":"0".repeat(64)},
                "size":7,"review":false}});
        let req = run(None, &image);
        assert!(req.valid());
        // 没有部署记录：十种加载器都按各自的子目录发布，不读取 deployments/*.json。
        let authorized = authorize(service, &req, &journal)?;
        assert_eq!(authorized.child, "plugins");
        assert_eq!(authorized.check.instance_id, Some(id));
        assert_eq!(authorized.check.revision.as_deref(), Some("3"));
        assert_eq!(
            serde_json::to_value(authorized.check.minecraft.as_ref().unwrap())?,
            json!({"mode":"docker","folder":"plugins","environmentId":null,"engineId":null})
        );
        for (loader, folder) in protocol::MOD_FOLDERS {
            journal["target"]["core"] = json!(loader);
            let authorized = authorize(service, &req, &journal)?;
            assert_eq!(authorized.child, folder, "{loader}");
            assert_eq!(
                authorized
                    .check
                    .minecraft
                    .as_ref()
                    .unwrap()
                    .folder
                    .as_deref(),
                Some(folder)
            );
        }
        for unknown in ["vanilla", "quilt", "Paper", ""] {
            journal["target"]["core"] = json!(unknown);
            assert!(authorize(service, &req, &journal).is_err(), "{unknown}");
        }
        journal["target"]["core"] = json!("purpur");
        // 伪造目录、模式或加载器之外的请求字段，在触碰发布目录之前就被拒绝。
        for (pointer, value) in [
            ("/target/directory", json!(work.path())),
            ("/target/mode", json!("native")),
            ("/target/instanceId", json!("not-a-uuid")),
            ("/writer/nonce", json!(Uuid::new_v4())),
            ("/alreadyInstalled", json!(true)),
        ] {
            let mut forged = journal.clone();
            *forged.pointer_mut(pointer).unwrap() = value.clone();
            assert!(authorize(service, &req, &forged).is_err(), "{pointer}");
        }
        let mut forged = journal.clone();
        forged["proof"] = json!({"name":"a-plugin.jar"});
        assert!(authorize(service, &req, &forged).is_err());
        // 带部署任务的请求必须同时给出原记录和 Java 主版本；不能借省略 Java 降级为无记录发布。
        let deployment = Uuid::new_v4();
        journal["target"]["deploymentTaskId"] = json!(deployment);
        assert!(authorize(service, &req, &journal).is_err());
        assert!(authorize(service, &run(Some(21), &image), &journal).is_err());
        let key = hex::encode(Sha256::digest(game.as_os_str().as_bytes()));
        let record = json!({"taskId":deployment,"directory":game,"core":"purpur","minecraftVersion":"1.21.1",
            "build":"42","javaMajor":21,"status":"deployed","eula":"accepted",
            "runtime":{"kind":"image","engineId":"fixture-engine","expectedImageId":image},
            "template":{"input":{"config":{"args":["java21","-jar","purpur.jar"]}}}});
        atomic(
            &deployments,
            &deployments.join(format!("{key}.json")),
            &serde_json::to_vec(&record)?,
        )?;
        // 原部署绑定仍逐项核对记录、Java 主版本、镜像与启动参数。
        let bound = authorize(service, &run(Some(21), &image), &journal)?;
        assert_eq!(
            serde_json::to_value(bound.check.minecraft.as_ref().unwrap())?,
            json!({"mode":"docker","program":"java21","args":["-jar","purpur.jar"],"environmentId":null,"engineId":"fixture-engine"})
        );
        assert!(authorize(service, &run(None, &image), &journal).is_err());
        assert!(authorize(service, &run(Some(17), &image), &journal).is_err());
        assert!(
            authorize(
                service,
                &run(Some(21), &format!("sha256:{}", "e".repeat(64))),
                &journal
            )
            .is_err()
        );
        journal
            .get_mut("target")
            .unwrap()
            .as_object_mut()
            .unwrap()
            .remove("deploymentTaskId");
        assert!(authorize(service, &run(Some(21), &image), &journal).is_err());
        // 实例核对：必须是该实例自己的容器、镜像与可写 /data，且已停止、修订号一致、占用仍在。
        // 发布身份是目标目录属主，随运行测试的用户变化（CI 的 runner 不是 root）。
        let owner = fixture.owner.clone();
        let identity = WriterIdentity {
            image: &image,
            user: &owner,
        };
        let check = authorize(service, &req, &journal)?.check;
        service.check_mounts(check.clone(), Some(identity)).await?;
        for mode in [RUNNING, OTHER_IMAGE, OTHER_SOURCE, REMOVED] {
            fixture.mode.store(mode, Ordering::Relaxed);
            assert!(
                service
                    .check_mounts(check.clone(), Some(identity))
                    .await
                    .is_err(),
                "mode {mode}"
            );
        }
        fixture.mode.store(HEALTHY, Ordering::Relaxed);
        let mut stale = check.clone();
        stale.revision = Some("2".into());
        assert!(service.check_mounts(stale, Some(identity)).await.is_err());
        assert!(
            service
                .check_mounts(
                    check.clone(),
                    Some(WriterIdentity {
                        image: &format!("sha256:{}", "e".repeat(64)),
                        user: &owner,
                    }),
                )
                .await
                .is_err()
        );
        // 实际挂载里多出一个匿名卷遮住 /data/plugins 时拒绝：宿主写入成功但容器内看不到 JAR。
        fixture.mode.store(ANONYMOUS_VOLUME, Ordering::Relaxed);
        let shadowed = service
            .check_mounts(check.clone(), Some(identity))
            .await
            .unwrap_err();
        assert!(shadowed.message.contains("/data/plugins"), "{shadowed}");
        assert!(service.steam_check(check.clone()).await.is_err());
        // 占用其他目录的匿名卷不影响本次加载器目录。
        {
            let mut request = check.clone();
            request.minecraft.as_mut().unwrap().folder = Some("mods".into());
            service.steam_check(request).await?;
        }
        fixture.mode.store(HEALTHY, Ordering::Relaxed);
        // 原容器的运行用户（容器未声明时沿用镜像默认用户，都为空即 root）必须是发布身份，
        // 即目录属主；给不出确定 uid:gid 的写法无法核实，同样拒绝代写。
        let root = "0:0";
        let other = if owner == "1000:1000" {
            "0:0"
        } else {
            "1000:1000"
        };
        for (container_user, image_user, allowed) in [
            (owner.clone(), owner.clone(), true),
            (owner.clone(), other.to_owned(), true),
            (String::new(), owner.clone(), true),
            (other.to_owned(), String::new(), false),
            (String::new(), other.to_owned(), false),
            (root.to_owned(), String::new(), owner == root),
            (String::new(), root.to_owned(), owner == root),
            ("1000".to_owned(), String::new(), false),
            ("minecraft".to_owned(), String::new(), false),
            (String::new(), "minecraft".to_owned(), false),
            ("0:0:1000".to_owned(), String::new(), false),
        ] {
            {
                let mut policy = fixture.policy.lock().unwrap();
                policy.container_user = container_user.clone();
                policy.image_user = image_user.clone();
            }
            let result = service.check_mounts(check.clone(), Some(identity)).await;
            assert_eq!(result.is_ok(), allowed, "{container_user}/{image_user}");
            if let Err(error) = result {
                assert!(error.message.contains("运行用户"), "{error}");
            }
        }
        // 助手镜像：publish_mod.pl 只支持 amd64；/data 之外的 VOLUME 声明会在助手上生成匿名卷。
        for (architecture, volumes, allowed) in [
            ("amd64", json!({}), true),
            ("amd64", json!({"/data":{}}), true),
            ("arm64", json!({}), false),
            ("amd64", json!({"/cache":{}}), false),
            ("amd64", json!({"/data/plugins":{}}), false),
            ("amd64", json!({"/data":{},"/tmp":{}}), false),
        ] {
            {
                let mut policy = fixture.policy.lock().unwrap();
                policy.container_user = owner.clone();
                policy.image_user = owner.clone();
                policy.architecture = architecture.into();
                policy.volumes = volumes.clone();
            }
            let result = service.check_mounts(check.clone(), Some(identity)).await;
            assert_eq!(result.is_ok(), allowed, "{architecture} {volumes}");
        }
        {
            let mut policy = fixture.policy.lock().unwrap();
            policy.architecture = "amd64".into();
            policy.volumes = json!({});
        }
        gsm_steam_maintenance::Store::new(state)
            .lock()?
            .release(task, &scope)?;
        assert!(service.check_mounts(check, Some(identity)).await.is_err());
        fixture.server.abort();
        Ok(())
    }

    #[tokio::test]
    async fn never_started_instance_is_checked_against_declared_volumes() -> anyhow::Result<()> {
        let work = tempfile::tempdir()?;
        let game = work.path().join("game");
        let mods = game.join("mods");
        fs::create_dir_all(&mods)?;
        let definition = json!({"mode":"docker","image":"ghcr.io/example/neoforge:latest",
            "args":["java","-jar","server.jar"],"workingDir":"/data",
            "mounts":[{"source":game,"target":"/data"}]});
        let fixture = engine_fixture(&game, definition).await?;
        let service = &fixture.service;
        let state = service.store.node_state();
        let (task, id) = (Uuid::new_v4(), fixture.instance);
        let scope = Scope::capture(&game)?;
        gsm_steam_maintenance::Store::new(state)
            .lock()?
            .claim(gsm_steam_maintenance::Lease {
                task,
                instance: Some(id),
                scope: scope.clone(),
            })?;
        // 实例从未启动：没有容器可以查看实际挂载。
        {
            let guard = service.store.lock()?;
            let mut data = guard.read()?;
            data.instances.get_mut(&id).unwrap().binding = None;
            guard.write(&data)?;
        }
        let request = CheckRequest {
            task_id: task,
            instance_id: Some(id),
            revision: Some("3".into()),
            minecraft: Some(MinecraftCheck::mode_only("docker", "mods")),
        };
        // 镜像 VOLUME 声明落在加载器目录之下：首次启动会生成匿名卷遮住 /data/mods。
        fixture.policy.lock().unwrap().volumes = json!({"/data/mods":{}});
        let shadowed = service.steam_check(request.clone()).await.unwrap_err();
        assert!(shadowed.message.contains("/data/mods"), "{shadowed}");
        fixture.policy.lock().unwrap().volumes = json!({"/data/mods/extra":{}});
        assert!(service.steam_check(request.clone()).await.is_err());
        // 与本次加载器目录无关的声明（/data 本身、其他子目录）不拦。
        for volumes in [
            json!({}),
            json!({"/data":{}}),
            json!({"/data/plugins":{}}),
            json!({"/cache":{}}),
        ] {
            fixture.policy.lock().unwrap().volumes = volumes.clone();
            service.steam_check(request.clone()).await?;
        }
        fixture.policy.lock().unwrap().volumes = json!({"/data/plugins":{}});
        let mut plugins = request.clone();
        plugins.minecraft.as_mut().unwrap().folder = Some("plugins".into());
        assert!(service.steam_check(plugins).await.is_err());
        fixture.policy.lock().unwrap().volumes = json!({"/cache":{}});
        service.steam_check(request).await?;
        gsm_steam_maintenance::Store::new(state)
            .lock()?
            .release(task, &scope)?;
        fixture.server.abort();
        Ok(())
    }
}
