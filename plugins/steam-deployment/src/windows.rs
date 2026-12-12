use crate::challenge::Secret;
use anyhow::{Context, Result, ensure};
use gsm_pty_runtime::{CreateSpec, PrivateSession};
use gsm_steam_maintenance::protocol::Stage;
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

pub(crate) fn arguments(
    stage: Stage,
    target: Option<&Path>,
    account: Option<&str>,
) -> Option<Vec<String>> {
    let mut args = stage.args(target, account)?;
    if let Stage::Download { app_id, .. } = stage {
        // 私有缓存为空时仅更新索引仍可能缺少配置，安装前显式读取目标应用。
        let index = args.iter().position(|arg| arg == "+app_update")?;
        args.splice(
            index..index,
            [
                "+app_info_update".into(),
                "1".into(),
                "+app_info_print".into(),
                app_id.to_string(),
            ],
        );
    }
    Some(args)
}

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

    /// 发行安装目录提供工具入口，不与账号或游戏目录共用运行配置。
    pub(crate) fn run(&self, operation: Uuid, profile: &Path, args: Vec<String>) -> Result<Run> {
        let profile = tool_path(profile);
        let exe = profile.join("steamcmd.exe");
        if !exe.try_exists()? {
            let mut source = File::open(&self.0).context("节点 SteamCMD 已改变，未启动")?;
            let mut staged = tempfile::NamedTempFile::new_in(&profile)?;
            std::io::copy(&mut source, &mut staged).context("准备账号私有 SteamCMD 入口失败")?;
            staged.as_file().sync_all()?;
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
        Run::start(PrivateSession::spawn(&spec, &environment)?)
    }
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

    #[test]
    fn cold_cache_download_fetches_target_configuration_after_login() {
        let directory = r"D:\Game Servers\Soldat";
        let target = Some(Path::new(directory));
        let account = Some("Account_2");
        for login in [None, account] {
            for validate in [false, true] {
                let stage = Stage::Download {
                    app_id: 638500.try_into().unwrap(),
                    validate,
                };
                let args = arguments(stage, target, login).unwrap();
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
                assert!(arguments(stage, Some(Path::new("relative")), login).is_none());
            }
        }
        for stage in [Stage::Login, Stage::VerifyLogin] {
            assert_eq!(
                arguments(stage, target, account),
                stage.args(target, account)
            );
        }
        assert_eq!(
            arguments(Stage::Probe, None, None),
            Stage::Probe.args(None, None)
        );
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
        let args = arguments(
            Stage::Download {
                app_id: id,
                validate: true,
            },
            Some(&target),
            None,
        )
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
