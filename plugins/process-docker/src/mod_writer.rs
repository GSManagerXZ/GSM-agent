//! 仅为已认领的 Minecraft 安装任务发布一个已校验文件；不接受外部挂载或命令。
use super::*;
use gsm_steam_maintenance::{
    object_id,
    protocol::{CheckRequest, MinecraftCheck},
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
        let child = match target["core"].as_str() {
            Some("paper") => "plugins",
            Some("forge" | "fabric") => "mods",
            _ => anyhow::bail!("无法确定原加载器的安装目录"),
        };
        let instance = serde_json::from_value::<Uuid>(target["instanceId"].clone())?;
        let key = hex::encode(Sha256::digest(req.directory.as_os_str().as_bytes()));
        let record = read_json::<Value>(
            &data.join("deployments").join(format!("{key}.json")),
            262144,
        )?
        .context("缺少原部署记录")?;
        ensure!(
            record["taskId"].is_string()
                && record["taskId"] == target["deploymentTaskId"]
                && record["status"] == "deployed"
                && record["eula"] == "accepted"
                && ["directory", "minecraftVersion", "core", "build"]
                    .iter()
                    .all(|k| record[*k].is_string() && record[*k] == target[*k])
                && record["javaMajor"] == req.java_major
                && record["runtime"]
                    == json!({"kind":"image","engineId":req.engine_id,"expectedImageId":req.expected_image_id}),
            "部署任务、版本或镜像不符"
        );
        let mut argv: Vec<String> =
            serde_json::from_value(record["template"]["input"]["config"]["args"].clone())?;
        ensure!(!argv.is_empty(), "缺少容器启动定义");
        let check = CheckRequest {
            task_id: req.task_id,
            instance_id: Some(instance),
            revision: Some(serde_json::from_value(target["revision"].clone())?),
            minecraft: Some(MinecraftCheck {
                mode: "docker".into(),
                program: argv.remove(0),
                args: argv,
                environment_id: None,
                engine_id: Some(req.engine_id.clone()),
            }),
        };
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
                && pending["size"] == input.len()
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
            .check_mounts(self.check.clone(), Some(&req.expected_image_id))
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
            java_major: 21,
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
}
