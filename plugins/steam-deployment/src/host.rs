use crate::challenge::Secret;
use anyhow::{Context, Result, ensure};
use gsm_plugin_sdk::CallError;
use gsm_pty_runtime::{CreateSpec, PrivateSession};
use gsm_steam_maintenance::protocol::{RunRequest, Stage};
use std::{
    collections::BTreeMap,
    ffi::OsString,
    fs::{self, File},
    io::{Read, Write},
    path::{Path, PathBuf},
};
use tokio::sync::{mpsc, oneshot};
use uuid::Uuid;
use zeroize::Zeroizing;

#[cfg(windows)]
pub(crate) const ENTRY: &str = "steamcmd.exe";
#[cfg(windows)]
pub(crate) const LIBRARY: &str = "steam.dll";
#[cfg(target_os = "linux")]
pub(crate) const ENTRY: &str = "steamcmd.sh";
#[cfg(target_os = "linux")]
pub(crate) const LIBRARY: &str = "linux32/steamclient.so";
#[cfg(target_os = "linux")]
const BINARY: &str = "linux32/steamcmd";

pub(crate) struct Tool {
    executable: PathBuf,
    disabled: bool,
}

#[derive(Debug)]
pub(crate) struct NotInitialized;

impl std::fmt::Display for NotInitialized {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "[STEAM_NOT_INITIALIZED] 禁更需要已初始化的 SteamCMD（含 {LIBRARY}）；请先初始化来源或明确关闭禁更，再重新探测"
        )
    }
}

impl std::error::Error for NotInitialized {}

// 只在系统明确报告不存在且能确认上级目录时回退；损坏链接、文件冒充目录、
// 离线卷及权限错误都不能让任务悄悄改用另一套来源。
pub(crate) fn missing(directory: Option<&Path>) -> bool {
    let Some(path) = directory.filter(|p| !p.as_os_str().is_empty()) else {
        return true;
    };
    if !path.is_absolute() || path.to_string_lossy().chars().any(char::is_control)
        || cfg!(windows) && path.components().any(|part| matches!(part, std::path::Component::Normal(name) if name.to_string_lossy().contains(['<','>',':','"','|','?','*']))) {
        return false;
    }
    let exe = path.join(ENTRY);
    for item in exe.ancestors() {
        match fs::symlink_metadata(item) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Ok(_) => return item != exe && fs::metadata(item).is_ok_and(|m| m.is_dir()),
            Err(_) => return false,
        }
    }
    false
}

// SteamCMD 的工作目录、用户目录和 force_install_dir 使用 Win32 写法。
// 只有普通路径仍指向同一规范对象时才能去掉扩展前缀。
#[cfg(windows)]
pub(crate) fn tool_path(path: &Path) -> PathBuf {
    let Some(value) = path.to_str().and_then(|s| s.strip_prefix(r"\\?\")) else {
        return path.to_owned();
    };
    let plain = match value.strip_prefix(r"UNC\") {
        Some(unc) => PathBuf::from(format!(r"\\{unc}")),
        None => PathBuf::from(value),
    };
    if plain.is_absolute() && plain.canonicalize().is_ok_and(|resolved| resolved == path) {
        plain
    } else {
        path.to_owned()
    }
}

#[cfg(target_os = "linux")]
pub(crate) fn tool_path(path: &Path) -> PathBuf {
    path.to_owned()
}

fn header_matches(path: &Path, expected: &[u8]) -> Result<bool> {
    ensure!(
        fs::symlink_metadata(path)?.is_file(),
        "SteamCMD 来源不是普通文件"
    );
    let mut file = File::open(path).context("无法读取节点 SteamCMD 程序")?;
    let mut header = [0u8; 4];
    file.read_exact(&mut header[..expected.len()])
        .context("无法读取节点 SteamCMD 可执行文件头")?;
    Ok(&header[..expected.len()] == expected)
}

/// 准备阶段被调用方撤离中止时的哨兵错误；不向外暴露为用户启动失败。
#[derive(Debug)]
struct PrepareAborted;

impl std::fmt::Display for PrepareAborted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SteamCMD 启动准备已中止")
    }
}

impl std::error::Error for PrepareAborted {}

fn check_active(aborted: &impl Fn() -> bool) -> Result<()> {
    if aborted() {
        return Err(PrepareAborted.into());
    }
    Ok(())
}

fn copy_interruptible(
    source: &mut impl Read,
    target: &mut impl Write,
    aborted: &impl Fn() -> bool,
) -> Result<()> {
    let mut buffer = [0u8; 64 * 1024];
    loop {
        check_active(aborted)?;
        let read = match source.read(&mut buffer) {
            Ok(0) => return Ok(()),
            Ok(n) => n,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error.into()),
        };
        check_active(aborted)?;
        target.write_all(&buffer[..read])?;
    }
}

/// 已完成磁盘复制与环境目录准备的启动规格；本身不持有文件句柄，也不启动子进程。
pub(crate) struct PreparedRun {
    spec: CreateSpec,
    environment: BTreeMap<String, OsString>,
}

impl PreparedRun {
    /// 仅在调用方复核未取消且未超期后，实际拉起私有控制台子进程。
    pub(crate) fn spawn(self) -> Result<Run> {
        Run::start(PrivateSession::spawn(&self.spec, &self.environment)?)
    }
}

impl Tool {
    pub(crate) fn locate(directory: &Path, disabled: bool) -> Result<Self> {
        ensure!(
            directory.is_absolute(),
            "SteamCMD 安装目录必须为宿主绝对路径"
        );
        let executable = directory
            .join(ENTRY)
            .canonicalize()
            .with_context(|| format!("未在节点插件指定的目录找到 {ENTRY}；请检查来源后重试"))?;
        let tool = Self {
            executable,
            disabled,
        };
        #[cfg(windows)]
        ensure!(
            header_matches(&tool.executable, b"MZ")?,
            "节点 steamcmd.exe 不是有效的 Windows 程序"
        );
        #[cfg(target_os = "linux")]
        {
            use std::os::unix::fs::PermissionsExt;
            let binary = tool.directory().join(BINARY);
            ensure!(
                fs::symlink_metadata(tool.directory().join("linux32"))?.is_dir()
                    && header_matches(&tool.executable, b"#!")?
                    && header_matches(&binary, b"\x7fELF")?,
                "SteamCMD 缺少有效的 steamcmd.sh 或 linux32/steamcmd；请检查来源后重试"
            );
            for program in [&tool.executable, &binary] {
                ensure!(
                    fs::metadata(program)?.permissions().mode() & 0o111 != 0,
                    "SteamCMD 脚本或程序不可执行；请核对安装来源后重试"
                );
            }
        }
        let signature: &[u8] = if cfg!(windows) { b"MZ" } else { b"\x7fELF" };
        if disabled && !header_matches(&tool.directory().join(LIBRARY), signature).unwrap_or(false)
        {
            return Err(NotInitialized.into());
        }
        Ok(tool)
    }

    pub(crate) fn directory(&self) -> &Path {
        self.executable.parent().expect("可执行文件一定有父目录")
    }

    pub(crate) fn probe_key(&self) -> Result<String> {
        self.probe_key_at(self.directory())
    }

    pub(crate) fn probe_key_at(&self, destination: &Path) -> Result<String> {
        use sha2::{Digest, Sha256};
        let mut hash = Sha256::new();
        hash.update([self.disabled as u8]);
        for path in [
            self.executable.clone(),
            #[cfg(target_os = "linux")]
            self.directory().join(BINARY),
            self.directory().join(LIBRARY),
        ] {
            let metadata = match fs::metadata(&path) {
                Err(e)
                    if !self.disabled
                        && path == self.directory().join(LIBRARY)
                        && e.kind() == std::io::ErrorKind::NotFound =>
                {
                    continue;
                }
                meta => meta?,
            };
            #[cfg(windows)]
            hash.update(format!(
                "{:?}|{}|{:?}|{:?}",
                destination.join(path.file_name().expect("探测文件名")),
                metadata.len(),
                metadata.modified()?,
                metadata.created()?
            ));
            #[cfg(target_os = "linux")]
            {
                // 并非所有 Linux 文件系统都提供创建时间；同卷发布不改变 inode。
                use std::os::unix::fs::MetadataExt;
                hash.update(format!(
                    "{:?}|{}|{:?}|{}:{}",
                    destination.join(path.strip_prefix(self.directory())?),
                    metadata.len(),
                    metadata.modified()?,
                    metadata.dev(),
                    metadata.ino()
                ));
            }
        }
        Ok(format!("{:x}", hash.finalize()))
    }

    fn refresh(&self, profile: &Path, aborted: &impl Fn() -> bool) -> Result<()> {
        use gsm_steam_maintenance::object_id;
        ensure!(
            object_id(self.directory())? != object_id(profile)?,
            "[STEAM_CONFIG_CONFLICT] SteamCMD 来源与运行副本为同一目录，未写入；请更换来源后重试"
        );
        let stamp = profile.join(".gsm-source.sha256");
        let key = self.probe_key()?;
        // 关闭禁更时复用同一来源的已自更副本；切换来源或策略则重新播种。
        if !self.disabled
            && fs::symlink_metadata(profile.join(ENTRY)).is_ok_and(|m| m.is_file())
            && fs::symlink_metadata(&stamp).is_ok_and(|m| m.is_file() && m.len() == 64)
            && fs::read(&stamp)? == key.as_bytes()
        {
            return Ok(());
        }
        let mut copies = Vec::new();
        let stage = tempfile::tempdir_in(profile)?;
        for name in binaries(self.directory())? {
            check_active(aborted)?;
            let mut source =
                File::open(self.directory().join(&name)).context("读取 SteamCMD 来源文件失败")?;
            let current = source.metadata()?;
            let destination = stage.path().join(&name);
            #[cfg(target_os = "linux")]
            fs::create_dir_all(destination.parent().expect("运行文件有父目录"))?;
            let mut copy = File::create_new(destination)?;
            copy_interruptible(&mut source, &mut copy, aborted)
                .context("准备账号私有 SteamCMD 程序失败")?;
            #[cfg(target_os = "linux")]
            {
                use std::os::unix::fs::PermissionsExt;
                let mode = if current.permissions().mode() & 0o111 != 0 {
                    0o700
                } else {
                    0o600
                };
                copy.set_permissions(fs::Permissions::from_mode(mode))?;
            }
            copy.sync_all()?;
            let after = source.metadata()?;
            ensure!(
                current.len() == after.len() && current.modified()? == after.modified()?,
                "[STEAM_CONFIG_CHANGED] SteamCMD 来源在复制时已改变，请重新探测后重试"
            );
            copies.push(name);
        }
        check_active(aborted)?;
        ensure!(
            stage.path().join(ENTRY).is_file()
                && (!self.disabled || stage.path().join(LIBRARY).is_file())
                && self.probe_key()? == key,
            "[STEAM_CONFIG_CHANGED] SteamCMD 来源在复制时已改变，请重新探测后重试"
        );
        // 移开旧来源独有的运行库，防止继续加载；不清理登录和缓存。
        let mut previous = None;
        if stamp.try_exists()? {
            fs::remove_file(&stamp)?;
        }
        for old in binaries(profile)? {
            if !stage.path().join(&old).try_exists()? {
                let destination = match &previous {
                    Some(path) => path,
                    None => previous.insert(
                        tempfile::Builder::new()
                            .prefix(".gsm-previous-")
                            .tempdir_in(profile)?
                            .keep(),
                    ),
                };
                let moved = destination.join(&old);
                #[cfg(target_os = "linux")]
                fs::create_dir_all(moved.parent().expect("运行文件有父目录"))?;
                fs::rename(profile.join(old), moved)?;
            }
        }
        for name in copies {
            #[cfg(target_os = "linux")]
            fs::create_dir_all(profile.join(&name).parent().expect("运行文件有父目录"))?;
            fs::rename(stage.path().join(&name), profile.join(name))?;
        }
        let mut ready = File::create_new(stamp)?;
        ready.write_all(key.as_bytes())?;
        ready.sync_all()?;
        Ok(())
    }

    /// 仅准备私有 SteamCMD 副本与隔离环境变量，绝不在准备线程内启动子进程。
    pub(crate) fn prepare_run(
        &self,
        operation: Uuid,
        profile: &Path,
        args: Vec<String>,
        aborted: impl Fn() -> bool,
    ) -> Result<PreparedRun> {
        check_active(&aborted)?;
        let profile = tool_path(profile);
        let exe = profile.join(ENTRY);
        self.refresh(&profile, &aborted)?;
        crate::policy::apply(&profile, self.disabled)?;
        let mut environment = BTreeMap::<String, OsString>::new();
        #[cfg(windows)]
        let inherited = ["SYSTEMROOT", "WINDIR", "PATH"];
        #[cfg(target_os = "linux")]
        let inherited = ["PATH", "LANG"];
        for name in inherited {
            if let Some(value) = std::env::var_os(name) {
                environment.insert(name.into(), value);
            }
        }
        #[cfg(windows)]
        let dirs = [
            ("APPDATA", "Roaming"),
            ("LOCALAPPDATA", "Local"),
            ("TEMP", "Temp"),
            ("TMP", "Temp"),
        ];
        #[cfg(target_os = "linux")]
        let dirs = [("TMPDIR", "tmp"), ("XDG_CACHE_HOME", ".cache")];
        for (key, suffix) in dirs {
            check_active(&aborted)?;
            let directory = profile.join(suffix);
            fs::create_dir_all(&directory).context("准备 SteamCMD 私有用户目录失败")?;
            environment.insert(key.into(), directory.into_os_string());
        }
        environment.insert(
            if cfg!(windows) { "USERPROFILE" } else { "HOME" }.into(),
            profile.as_os_str().to_owned(),
        );
        let spec = CreateSpec {
            operation_key: operation,
            program: exe
                .to_str()
                .context("SteamCMD 程序路径不能表示为 Unicode")?
                .to_owned(),
            args,
            cwd: Some(
                profile
                    .to_str()
                    .context("SteamCMD 运行路径不能表示为 Unicode")?
                    .to_owned(),
            ),
            cols: 160,
            rows: 30,
        };
        check_active(&aborted)?;
        Ok(PreparedRun { spec, environment })
    }

    #[cfg(all(test, windows))]
    pub(crate) fn run(&self, operation: Uuid, profile: &Path, args: Vec<String>) -> Result<Run> {
        self.prepare_run(operation, profile, args, || false)?
            .spawn()
    }
}

// 只播种运行文件，绝不从手工目录复制账号、配置或下载缓存。
fn binaries(root: &Path) -> Result<Vec<PathBuf>> {
    let mut files = Vec::new();
    #[cfg(windows)]
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        if entry
            .path()
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("exe") || ext.eq_ignore_ascii_case("dll"))
            && entry.file_type()?.is_file()
        {
            files.push(entry.file_name().into());
        }
    }
    #[cfg(target_os = "linux")]
    {
        if fs::symlink_metadata(root.join(ENTRY)).is_ok_and(|m| m.is_file()) {
            files.push(ENTRY.into());
        }
        for dir in ["linux32", "linux64"] {
            let path = root.join(dir);
            match fs::symlink_metadata(&path) {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                meta => ensure!(
                    meta?.is_dir(),
                    "SteamCMD 运行库目录被重定向，请检查来源后重试"
                ),
            }
            for entry in fs::read_dir(path)? {
                let entry = entry?;
                let name = entry.file_name();
                let text = name.to_string_lossy();
                if (matches!(text.as_ref(), "steamcmd" | "steamerrorreporter")
                    || text.ends_with(".so")
                    || text.contains(".so."))
                    && entry.file_type()?.is_file()
                {
                    files.push(Path::new(dir).join(name));
                }
            }
        }
    }
    Ok(files)
}

/// 节点私有 SteamCMD 的命令行：登录与缓存核验以账号目录为工作目录，其余使用调用方给定的目标。
pub(crate) fn launch_args(
    request: &RunRequest,
    profile: &Path,
    target: Option<&Path>,
) -> crate::service::Result<Vec<String>> {
    let target = match request.stage {
        Stage::Login | Stage::VerifyLogin => Some(profile),
        Stage::Probe | Stage::InspectAppInfo { .. } | Stage::Download { .. } => target,
    }
    .map(tool_path);
    request
        .stage
        .args(target.as_deref(), request.login_name.as_deref())
        .ok_or_else(|| CallError::invalid("SteamCMD 参数、路径或登录名无效"))
}

type Input = (Secret, oneshot::Sender<std::io::Result<()>>);

pub(crate) struct Run {
    console: PrivateSession,
    input: mpsc::Sender<Input>,
    output: mpsc::Receiver<std::io::Result<Zeroizing<Vec<u8>>>>,
    waiter: Option<tokio::task::JoinHandle<Result<gsm_pty_runtime::ExitInfo>>>,
    exit: Option<i32>,
}

impl Run {
    fn start(mut console: PrivateSession) -> Result<Self> {
        let mut reader = console
            .take_reader()
            .context("缺少 SteamCMD 私有输出管道")?;
        let mut writer = console
            .take_writer()
            .context("缺少 SteamCMD 私有输入管道")?;
        let wait = console
            .take_waiter()
            .context("缺少 SteamCMD 私有退出回执")?;
        let (input, mut requests) = mpsc::channel::<Input>(1);
        let (output, receive) = mpsc::channel(8);
        tokio::task::spawn_blocking(move || {
            let mut buffer = Zeroizing::new([0u8; 4096]);
            loop {
                match reader.read(&mut *buffer) {
                    Ok(0) => break,
                    Ok(n) => {
                        let next = Zeroizing::new(buffer[..n].to_vec());
                        buffer[..n].fill(0);
                        if output.blocking_send(Ok(next)).is_err() {
                            break;
                        }
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(error) => {
                        let _ = output.blocking_send(Err(error));
                        break;
                    }
                }
            }
        });
        tokio::task::spawn_blocking(move || {
            while let Some((secret, receipt)) = requests.blocking_recv() {
                let mut input = Zeroizing::new(Vec::with_capacity(secret.len() + 1));
                input.extend_from_slice(secret.as_bytes());
                drop(secret);
                input.push(if cfg!(windows) { b'\r' } else { b'\n' });
                let result = writer.write_all(&input).and_then(|()| writer.flush());
                drop(input);
                let succeeded = result.is_ok();
                let _ = receipt.send(result);
                if !succeeded {
                    break;
                }
            }
        });
        let waiter = tokio::task::spawn_blocking(wait);
        Ok(Self {
            console,
            input,
            output: receive,
            waiter: Some(waiter),
            exit: None,
        })
    }

    pub(crate) async fn read(&mut self) -> Result<Option<Zeroizing<Vec<u8>>>> {
        self.output
            .recv()
            .await
            .transpose()
            .context("SteamCMD 私有输出中断")
    }

    pub(crate) async fn write_secret(&mut self, secret: Secret) -> Result<()> {
        let (reply, received) = oneshot::channel();
        self.input
            .send((secret, reply))
            .await
            .map_err(|_| anyhow::anyhow!("SteamCMD 已结束，未接收输入"))?;
        received
            .await
            .context("SteamCMD 输入结果未知，不要重发")?
            .context("写入 SteamCMD 失败，不要重发")
    }

    pub(crate) async fn wait(&mut self) -> Result<i32> {
        if let Some(exit) = self.exit {
            return Ok(exit);
        }
        let result = self
            .waiter
            .as_mut()
            .context("没有可校验的 SteamCMD 退出回执")?
            .await;
        self.waiter = None;
        let exit = result
            .context("SteamCMD 等待线程中断")??
            .code
            .context("SteamCMD 未报告退出码")?;
        self.exit = Some(exit);
        Ok(exit)
    }

    pub(crate) async fn stop(&mut self) -> Result<()> {
        self.console
            .terminate()
            .context("无法确认 SteamCMD 已停止")?;
        while self.output.recv().await.is_some() {}
        self.wait().await.map(|_| ())
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use crate::steamcmd::Action;

    #[test]
    fn cold_cache_download_fetches_target_configuration_after_login() {
        let directory = r"D:\Game Servers\Soldat";
        let target = Some(Path::new(directory));
        for login in [None, Some("Account_2")] {
            for (action, validate) in [(Action::Update, false), (Action::Install, true)] {
                let stage = action.downloads(638500.try_into().unwrap(), None, Default::default());
                let args = stage.args(target, login).unwrap();
                let mut expected = vec![
                    "+force_install_dir",
                    directory,
                    "+login",
                    login.unwrap_or("anonymous"),
                    "+app_info_update",
                    "1",
                    "+app_info_print",
                    "638500",
                    "+app_update",
                    "638500",
                ];
                if validate {
                    expected.push("validate");
                }
                expected.push("+quit");
                assert_eq!(&args[4..], expected);
                assert!(stage.args(Some(Path::new("relative")), login).is_none());
            }
        }
    }

    #[test]
    fn seeded_tools_switch_source_and_policy_without_copying_login_data() -> Result<()> {
        let first = tempfile::tempdir()?;
        let second = tempfile::tempdir()?;
        let account = tempfile::tempdir()?;
        let profile = account.path();
        for source in [first.path(), second.path()] {
            fs::write(source.join("steamcmd.exe"), b"MZ-entry")?;
            fs::write(source.join("steam.cfg"), b"custom")?;
            fs::write(source.join("loginusers.vdf"), b"source")?;
            fs::create_dir(source.join("package"))?;
            assert!(matches!(Tool::locate(source,true), Err(e) if e.is::<NotInitialized>()));
            Tool::locate(source, false)?;
        }
        fs::write(profile.join("loginusers.vdf"), b"cached")?;
        fs::write(first.path().join("steam.dll"), b"MZ-first")?;
        fs::write(first.path().join("runtime.DLL"), b"runtime")?;
        fs::write(second.path().join("steam.dll"), b"MZ-second")?;
        let prepare = |dir: &Path, disabled| {
            Tool::locate(dir, disabled)?.prepare_run(Uuid::new_v4(), profile, vec![], || false)
        };
        prepare(first.path(), true)?;
        assert_eq!(fs::read(profile.join("steam.cfg"))?, crate::policy::CONTENT);
        assert_eq!(fs::read(profile.join("runtime.DLL"))?, b"runtime");
        assert!(prepare(profile, true).is_err());
        prepare(second.path(), true)?;
        assert_eq!(fs::read(profile.join("steam.dll"))?, b"MZ-second");
        assert!(!profile.join("runtime.DLL").exists());
        prepare(second.path(), false)?;
        assert!(!profile.join("steam.cfg").exists());
        fs::write(profile.join("steamcmd.exe"), b"self-updated")?;
        prepare(second.path(), false)?;
        assert_eq!(fs::read(profile.join("steamcmd.exe"))?, b"self-updated");
        assert_eq!(fs::read(profile.join("loginusers.vdf"))?, b"cached");
        assert!(!profile.join("package").exists());
        assert_eq!(fs::read(first.path().join("steam.cfg"))?, b"custom");
        assert_eq!(fs::read(second.path().join("steam.cfg"))?, b"custom");
        Ok(())
    }

    #[test]
    fn aborted_prepare_stops_before_persisting_the_private_copy_or_user_dirs() -> Result<()> {
        let source_dir = tempfile::tempdir()?;
        let source_exe = source_dir.path().join("steamcmd.exe");
        let mut payload = vec![b'x'; 256 * 1024];
        payload[0] = b'M';
        payload[1] = b'Z';
        fs::write(&source_exe, &payload)?;

        let profile_dir = tempfile::tempdir()?;
        let profile = profile_dir.path().canonicalize()?;
        let tool = Tool::locate(source_dir.path(), false)?;

        // 入口已中止：不复制也不创建用户目录。
        let aborted = tool.prepare_run(Uuid::new_v4(), &profile, vec!["+quit".into()], || true);
        assert!(aborted.is_err());
        assert!(!profile.join("steamcmd.exe").exists());
        assert!(!profile.join("Roaming").exists());

        // 复制进行到第二块时中止：临时文件随 drop 自动删除，不落盘 steamcmd.exe。
        let checks = std::sync::atomic::AtomicUsize::new(0);
        let mid_abort = tool.prepare_run(Uuid::new_v4(), &profile, vec!["+quit".into()], || {
            checks.fetch_add(1, std::sync::atomic::Ordering::SeqCst) >= 3
        });
        assert!(mid_abort.is_err());
        assert!(!profile.join("steamcmd.exe").exists());
        assert!(!profile.join("Roaming").exists());

        // 正常完成准备后仅返回规格，不启动任何进程，且目录与副本就绪。
        let prepared =
            tool.prepare_run(Uuid::new_v4(), &profile, vec!["+quit".into()], || false)?;
        assert!(profile.join("steamcmd.exe").is_file());
        assert!(profile.join("Roaming").is_dir());
        assert_eq!(prepared.spec.args, vec!["+quit"]);
        Ok(())
    }

    #[tokio::test]
    async fn private_console_drains_and_confirms_exit_without_steam() -> Result<()> {
        let temp = tempfile::Builder::new().prefix("gsm private ").tempdir()?;
        let profile = temp.path().canonicalize()?;
        let plain = tool_path(&profile);
        assert_eq!(plain.canonicalize()?, profile);
        assert!(!plain.starts_with(r"\\?\"));
        let source = tempfile::tempdir()?;
        fs::copy(std::env::current_exe()?, source.path().join("steamcmd.exe"))?;
        let fixture = Tool::locate(source.path(), false)?;
        let mut run = fixture.run(Uuid::new_v4(), &profile, vec!["--list".into()])?;
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            let mut seen = false;
            while let Some(bytes) = run.read().await? {
                seen |= !bytes.is_empty();
            }
            assert!(seen);
            assert_eq!(run.wait().await?, 0);
            Ok::<_, anyhow::Error>(())
        })
        .await??;
        Ok(())
    }

    #[tokio::test]
    #[ignore = "需要真实 SteamCMD、联网及独立下载目录"]
    async fn soldat_cold_profile_downloads_with_private_console() -> Result<()> {
        let source = std::env::var_os("GSM_STEAM_TEST_TOOL")
            .context("需要 GSM_STEAM_TEST_TOOL 指向 SteamCMD 安装目录")?;
        let root = std::env::var_os("GSM_STEAM_TEST_ROOT")
            .context("需要 GSM_STEAM_TEST_ROOT 指向独立测试目录")?;
        let test = tempfile::Builder::new()
            .prefix("soldat-cold-")
            .tempdir_in(root)?;
        let profile = test.path().join("profile");
        let target = test.path().join("server");
        fs::create_dir_all(&profile)?;
        fs::create_dir_all(&target)?;
        let id = 638500.try_into().unwrap();
        let args = Action::Install
            .downloads(id, None, Default::default())
            .args(Some(&target), None)
            .context("构建测试参数失败")?;
        let mut run =
            Tool::locate(Path::new(&source), true)?.run(Uuid::new_v4(), &profile, args)?;
        tokio::time::timeout(std::time::Duration::from_secs(900), async {
            let mut output = crate::steamcmd::Output::new(id);
            while let Some(bytes) = run.read().await? {
                output.read(&bytes);
            }
            let exit = run.wait().await?;
            println!("Soldat SteamCMD 退出码：{exit}");
            ensure!(exit == 0, "真实 SteamCMD 安装失败：退出码 {exit}");
            ensure!(
                output.finish(true) == Ok(true),
                "未收到目标 App 的成功安装输出"
            );
            ensure!(
                target.join("soldatserver.exe").is_file(),
                "缺少 Soldat 服务端程序"
            );
            println!("Soldat 638500：成功输出、退出码及服务端文件均已验证");
            Ok::<_, anyhow::Error>(())
        })
        .await??;
        Ok(())
    }
}
