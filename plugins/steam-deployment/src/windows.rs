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

pub(crate) struct Tool(PathBuf);

// SteamCMD 的工作目录、用户目录和 force_install_dir 使用 Win32 写法。
// 只有普通路径仍指向同一规范对象时才能去掉扩展前缀。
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
    pub(crate) fn locate(directory: &Path) -> Result<Self> {
        ensure!(
            directory.is_absolute(),
            "SteamCMD 安装目录必须为宿主绝对路径"
        );
        let executable = directory
            .join("steamcmd.exe")
            .canonicalize()
            .context("未在节点管理指定的目录找到 steamcmd.exe")?;
        let mut file = File::open(&executable).context("无法读取节点 SteamCMD 程序")?;
        ensure!(file.metadata()?.is_file(), "节点 SteamCMD 不是普通文件");
        let mut header = [0; 2];
        file.read_exact(&mut header)
            .context("无法读取节点 SteamCMD 可执行文件头")?;
        ensure!(
            &header == b"MZ",
            "节点 steamcmd.exe 不是有效的 Windows 程序"
        );
        Ok(Self(executable))
    }

    pub(crate) fn directory(&self) -> &Path {
        self.0.parent().expect("可执行文件一定有父目录")
    }

    pub(crate) fn probe_key(&self) -> Result<String> {
        use sha2::{Digest, Sha256};
        let metadata = fs::metadata(&self.0)?;
        let serial = format!(
            "{:?}|{}|{:?}|{:?}",
            self.0,
            metadata.len(),
            metadata.modified()?,
            metadata.created()?
        );
        Ok(format!("{:x}", Sha256::digest(serial.as_bytes())))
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
        let exe = profile.join("steamcmd.exe");
        if !exe.try_exists()? {
            let mut source = File::open(&self.0).context("节点 SteamCMD 已改变，未启动")?;
            let mut staged = tempfile::NamedTempFile::new_in(&profile)?;
            copy_interruptible(&mut source, &mut staged, &aborted)
                .context("准备账号私有 SteamCMD 入口失败")?;
            check_active(&aborted)?;
            staged.as_file().sync_all()?;
            check_active(&aborted)?;
            staged.persist_noclobber(&exe)?;
        }
        let mut environment = BTreeMap::<String, OsString>::new();
        for name in ["SYSTEMROOT", "WINDIR", "PATH"] {
            if let Some(value) = std::env::var_os(name) {
                environment.insert(name.into(), value);
            }
        }
        for (key, suffix) in [
            ("APPDATA", "Roaming"),
            ("LOCALAPPDATA", "Local"),
            ("TEMP", "Temp"),
            ("TMP", "Temp"),
        ] {
            check_active(&aborted)?;
            let directory = profile.join(suffix);
            fs::create_dir_all(&directory).context("准备 SteamCMD 私有用户目录失败")?;
            environment.insert(key.into(), directory.into_os_string());
        }
        environment.insert("USERPROFILE".into(), profile.as_os_str().to_owned());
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

    /// 发行安装目录提供工具入口，不与账号或游戏目录共用运行配置。
    pub(crate) fn run(&self, operation: Uuid, profile: &Path, args: Vec<String>) -> Result<Run> {
        self.prepare_run(operation, profile, args, || false)?
            .spawn()
    }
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
                input.push(b'\r');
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

#[cfg(test)]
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
    fn aborted_prepare_stops_before_persisting_the_private_copy_or_user_dirs() -> Result<()> {
        let source_dir = tempfile::tempdir()?;
        let source_exe = source_dir.path().join("steamcmd.exe");
        let mut payload = vec![b'x'; 256 * 1024];
        payload[0] = b'M';
        payload[1] = b'Z';
        fs::write(&source_exe, &payload)?;

        let profile_dir = tempfile::tempdir()?;
        let profile = profile_dir.path().canonicalize()?;
        let tool = Tool::locate(source_dir.path())?;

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
        let fixture = Tool(std::env::current_exe()?);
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
        let mut run = Tool::locate(Path::new(&source))?.run(Uuid::new_v4(), &profile, args)?;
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
