use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::{
    fs, io,
    net::SocketAddr,
    path::{Component, Path, PathBuf},
    process::{Command, Stdio},
};

#[cfg(target_os = "linux")]
#[path = "platform/linux.rs"]
mod os;
#[cfg(windows)]
#[path = "platform/windows.rs"]
mod os;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Status {
    Missing,
    Stopped,
    Starting,
    Running {
        pid: u32,
    },
    // Windows 用已验证的原 process handle 同步等待；只有 systemd 状态读取会观测到 deactivating。
    #[cfg_attr(windows, allow(dead_code))]
    Stopping,
    Failed(String),
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Service {
    root: PathBuf,
    listen: SocketAddr,
    advertise: Option<String>,
}

impl Service {
    pub fn new(root: &Path, listen: SocketAddr, advertise: Option<&str>) -> Result<Self> {
        let path = root.to_str().context("安装位置须为有效 Unicode 路径")?;
        ensure!(
            root.is_absolute()
                && root.file_name().is_some()
                && !root
                    .components()
                    .any(|part| matches!(part, Component::ParentDir | Component::CurDir))
                && !path.chars().any(char::is_control),
            "安装位置必须是没有控制字符或上级跳转的绝对目录"
        );
        ensure!(listen.port() != 0, "后台服务监听端口不得为 0");
        if let Some(address) = advertise {
            ensure!(
                address.starts_with("https://")
                    && address.len() > 8
                    && !address.chars().any(|c| c.is_whitespace() || c.is_control()),
                "节点接入地址必须是有效 HTTPS 地址"
            );
        }
        Ok(Self {
            root: root.into(),
            listen,
            advertise: advertise.map(str::to_owned),
        })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }
    pub fn listen(&self) -> SocketAddr {
        self.listen
    }
    pub fn advertise(&self) -> Option<&str> {
        self.advertise.as_deref()
    }
    pub(super) fn state(&self) -> PathBuf {
        self.root.join("state")
    }
    pub(super) fn agent(&self) -> PathBuf {
        self.root
            .join("bin")
            .join(format!("gsm-agent{}", std::env::consts::EXE_SUFFIX))
    }
    pub(super) fn management(&self) -> PathBuf {
        self.root.join(".gsm-setup")
    }
    pub(super) fn serve_arguments(&self) -> Vec<std::ffi::OsString> {
        let mut args = vec![
            "--state".into(),
            self.state().into_os_string(),
            "serve".into(),
            "--listen".into(),
            self.listen.to_string().into(),
        ];
        if let Some(address) = self.advertise() {
            args.extend(["--advertise".into(), address.into()]);
        }
        args
    }

    pub fn prepare_root(&self) -> Result<()> {
        os::prepare_root(self)?;
        os::remember(self)
    }
    pub fn prepare_staging(&self, path: &Path) -> Result<()> {
        ensure!(
            path.parent() == Some(self.management().as_path()),
            "暂存目录须直接位于安装器管理目录中"
        );
        os::prepare_staging(self, path)
    }
    pub fn register(&self) -> Result<()> {
        os::register(self)
    }
    pub fn status(&self) -> Result<Status> {
        os::status(self)
    }
    pub fn start(&self) -> Result<()> {
        os::start(self)
    }
    pub fn stop(&self) -> Result<()> {
        os::stop(self)
    }
    pub fn unregister(&self) -> Result<()> {
        os::unregister(self)
    }
    pub fn reconfigure(&self, listen: SocketAddr, advertise: Option<&str>) -> Result<Self> {
        let next = Self::new(self.root(), listen, advertise)?;
        if self != &next {
            os::reconfigure(self, &next)?;
        }
        Ok(next)
    }
    pub fn forget_registration(&self) -> Result<()> {
        ensure!(
            self.status()? == Status::Missing,
            "后台服务仍存在，不能移除安装锚点"
        );
        os::forget(self)
    }
    pub fn logs(&self) -> Result<String> {
        Ok(format!(
            "Agent 按日归档日志：{}\n{}",
            self.state().join("logs").display(),
            os::logs(self)?
        ))
    }
    pub fn client_command(&self) -> Result<Command> {
        os::client_command(self)
    }
    pub fn agent_command(&self) -> Result<Command> {
        let mut command = os::agent_command(self)?;
        command
            .arg("--state")
            .arg(self.state())
            .stdin(Stdio::null());
        Ok(command)
    }
}

pub fn default_root() -> Result<PathBuf> {
    os::default_root()
}
pub fn is_admin() -> Result<bool> {
    os::is_admin()
}
pub fn discover() -> Result<Option<Service>> {
    os::discover()
}
pub use os::InstallationLock;
pub fn installation_lock() -> Result<InstallationLock> {
    os::installation_lock()
}

fn read_anchor(path: &Path) -> Result<Option<Service>> {
    let data = match fs::read(path) {
        Ok(data) => data,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error).context("无法读取系统安装锚点"),
    };
    let record: Service = serde_json::from_slice(&data).context("系统安装锚点损坏")?;
    Ok(Some(Service::new(
        record.root(),
        record.listen(),
        record.advertise(),
    )?))
}

fn write_anchor(path: &Path, service: &Service) -> Result<()> {
    let mut file = tempfile::NamedTempFile::new_in(path.parent().context("安装锚点没有父目录")?)?;
    use std::io::Write;
    file.write_all(&serde_json::to_vec(service)?)?;
    file.as_file().sync_all()?;
    file.persist_noclobber(path)
        .context("无法建立系统安装锚点（可能已存在）")?;
    Ok(())
}
