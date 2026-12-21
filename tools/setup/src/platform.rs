use crate::transport::Transport;
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::{
    fs, io,
    net::SocketAddr,
    path::{Component, Path, PathBuf},
    process::{Command, Stdio},
};

#[cfg(any(target_os = "linux", test))]
mod docker_plan;
#[cfg(target_os = "linux")]
pub(crate) use os::docker;
#[cfg(target_os = "linux")]
pub(crate) use os::runtime::{Engine, existing_access, running_engine};
#[cfg(target_os = "linux")]
#[path = "platform/linux.rs"]
mod os;
#[cfg(target_os = "linux")]
pub(crate) use os::{
    deploy_file_bundle_gate, file_bundle_gate_supported, file_bundle_hold, file_manager,
};
#[cfg(windows)]
#[path = "platform/windows.rs"]
mod os;
pub(crate) use os::{autostart, panel};
#[cfg(windows)]
pub(crate) use os::{boot, firewall, write_policy_lock};

// 仅由本机安装入口在持锁、确认运行状态后调用。更新过程的临时停机不改变自启。
pub(crate) fn sync_boot_after_install(target: crate::plugin_policy::Target, running: bool) {
    if running && let Err(error) = autostart(target, true) {
        let name = match target {
            crate::plugin_policy::Target::Agent => "Agent",
            crate::plugin_policy::Target::Panel => "面板",
        };
        eprintln!(
            "{name}已安装，但未确认开机自启：{error:#}。请核对权限后从管理菜单再次选择启动。"
        );
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
#[cfg(target_os = "linux")]
pub struct RuntimePlan {
    docker_gid: Option<u32>,
    pub note: &'static str,
}

#[cfg(target_os = "linux")]
impl RuntimePlan {
    pub fn grants_docker(self) -> bool {
        self.docker_gid.is_some()
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
#[cfg(target_os = "linux")]
pub struct NativeDelegationPlan {
    delegate: bool,
    pub note: &'static str,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg(target_os = "linux")]
pub enum NativeDelegationStatus {
    Unregistered,
    WaitingForIdle,
    NextActivation { enabled: bool, runner_active: bool },
}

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
    // 省略默认值，使旧 systemd 单元的登记注释和逐字节校验保持不变。
    #[serde(default, skip_serializing_if = "Transport::is_https")]
    transport: Transport,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    https_files: Option<(PathBuf, PathBuf)>,
}

impl Service {
    pub fn new(
        root: &Path,
        listen: SocketAddr,
        advertise: Option<&str>,
        transport: Transport,
    ) -> Result<Self> {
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
            let scheme = transport.scheme();
            let prefix = format!("{scheme}://");
            ensure!(
                address.starts_with(&prefix)
                    && address.len() > prefix.len()
                    && !address.chars().any(|c| c.is_whitespace() || c.is_control()),
                "节点接入地址与管理传输不匹配：需要有效的 {scheme}:// 地址"
            );
        }
        Ok(Self {
            root: root.into(),
            listen,
            advertise: advertise.map(str::to_owned),
            transport,
            https_files: None,
        })
    }

    fn validated(&self) -> Result<Self> {
        Self::new(
            self.root(),
            self.listen(),
            self.advertise(),
            self.transport(),
        )?
        .with_https_files(self.https_files.clone())
    }

    pub fn with_https_files(mut self, files: Option<(PathBuf, PathBuf)>) -> Result<Self> {
        if let Some((cert, key)) = &files {
            ensure!(self.transport == Transport::Https, "证书只能用于 HTTPS");
            for path in [cert, key] {
                ensure!(
                    path.is_absolute()
                        && path
                            .to_str()
                            .is_some_and(|s| !s.chars().any(char::is_control)),
                    "证书路径必须是无控制字符的绝对路径"
                );
            }
        }
        self.https_files = files;
        Ok(self)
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
    pub fn transport(&self) -> Transport {
        self.transport
    }
    pub fn uses_external_tls(&self) -> bool {
        self.https_files.is_some()
    }
    pub fn https_files(&self) -> Option<&(PathBuf, PathBuf)> {
        self.https_files.as_ref()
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
        if self.transport() == Transport::Plaintext {
            args.push("--plaintext".into());
        }
        if let Some(address) = self.advertise() {
            args.extend(["--advertise".into(), address.into()]);
        }
        if let Some((cert, key)) = &self.https_files {
            args.extend([
                "--tls-cert".into(),
                cert.clone().into_os_string(),
                "--tls-key".into(),
                key.clone().into_os_string(),
                "--tls-pin".into(),
            ]);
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
    pub fn prepare_plugin_owner(&self, id: &str, enabled: bool) -> Result<()> {
        #[cfg(target_os = "linux")]
        return os::prepare_plugin_owner(self, id, enabled);
        #[cfg(not(target_os = "linux"))]
        {
            let _ = (id, enabled);
            Ok(())
        }
    }
    #[cfg(target_os = "linux")]
    pub fn plan_native_delegation(&self, enabled: bool) -> Result<NativeDelegationPlan> {
        os::runner_delegation::plan(enabled)
    }
    #[cfg(target_os = "linux")]
    pub fn configure_native_delegation(
        &self,
        plan: NativeDelegationPlan,
    ) -> Result<NativeDelegationStatus> {
        os::configure_native_delegation(self, plan.delegate)
    }
    pub fn remove_plugin_owner(&self, id: &str) -> Result<()> {
        #[cfg(target_os = "linux")]
        return os::remove_plugin_owner(self, id);
        #[cfg(not(target_os = "linux"))]
        {
            let _ = id;
            Ok(())
        }
    }
    #[cfg(target_os = "linux")]
    pub fn plan_runtime(&self, docker_enabled: bool) -> Result<RuntimePlan> {
        os::runtime::plan(docker_enabled)
    }
    #[cfg(target_os = "linux")]
    pub fn resync_runtime(&self) -> Result<bool> {
        os::runtime::resync(self)
    }
    #[cfg(target_os = "linux")]
    pub fn configure_runtime(&self, grant: bool) -> Result<()> {
        os::runtime::configure(self, grant)
    }
    #[cfg(target_os = "linux")]
    pub fn check_runtime(&self, plan: RuntimePlan, grant: bool) -> Result<bool> {
        if let Status::Running { pid } = self.status()? {
            os::runtime::effective(pid, grant, plan)
        } else {
            Ok(true)
        }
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
    pub fn stop_clients(&self, executable: &Path) -> Result<()> {
        os::stop_clients(executable)
    }
    #[cfg(target_os = "linux")]
    pub fn pause_runners(&self) -> Result<()> {
        os::pause_runners(self)
    }
    #[cfg(target_os = "linux")]
    pub fn resume_pty(&self) -> Result<()> {
        os::resume_pty(self)
    }
    pub fn unregister(&self) -> Result<()> {
        os::unregister(self)
    }
    pub fn with_network(
        &self,
        listen: SocketAddr,
        advertise: Option<&str>,
        transport: Transport,
    ) -> Result<Self> {
        transport.validate_network(listen, advertise)?;
        Self::new(self.root(), listen, advertise, transport)?.with_https_files(
            if transport.is_https() {
                self.https_files.clone()
            } else {
                None
            },
        )
    }
    pub fn reconfigure(&self, next: &Self) -> Result<()> {
        ensure!(self.root() == next.root(), "不能通过网络设置更改安装位置");
        if self != next {
            os::reconfigure(self, next)?;
        }
        Ok(())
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
        self.agent_command_for(&self.agent())
    }

    pub fn owner_command(&self) -> Result<Command> {
        #[cfg(target_os = "linux")]
        let mut command = os::owner_command(self)?;
        #[cfg(not(target_os = "linux"))]
        let mut command = os::installed_command(self, &self.agent())?;
        command
            .arg("--state")
            .arg(self.state())
            .stdin(Stdio::null());
        Ok(command)
    }

    pub fn agent_command_for(&self, executable: &Path) -> Result<Command> {
        let mut command = os::installed_command(self, executable)?;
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
#[cfg(target_os = "linux")]
pub(super) fn updater_state_owner(service: &Service) -> Result<(u32, u32)> {
    os::updater_state_owner(service)
}

#[cfg(windows)]
pub(super) fn updater_directory(path: &Path, create: bool) -> Result<bool> {
    os::updater_directory(path, create)
}
#[cfg(windows)]
pub(super) fn updater_file(path: &Path) -> Result<bool> {
    os::updater_file(path)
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
    Ok(Some(record.validated()?))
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn configured_tls_service_publishes_a_pinnable_fingerprint() -> Result<()> {
        let root = tempfile::tempdir()?;
        let service = Service::new(
            &root.path().join("GSManager"),
            "[::]:4941".parse()?,
            Some("https://[::1]:4941"),
            Transport::Https,
        )?
        .with_https_files(Some((
            root.path().join("fullchain.pem"),
            root.path().join("privkey.pem"),
        )))?;
        let args = service.serve_arguments();
        assert!(args.iter().any(|arg| arg == "--tls-pin"));
        assert_eq!(service.listen(), "[::]:4941".parse()?);
        Ok(())
    }

    #[test]
    fn legacy_anchor_discovery_and_transport_round_trip() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let anchor = tmp.path().join("registration.json");
        let root = tmp.path().join("GSManager");
        let legacy = serde_json::json!({
            "root": root,
            "listen": "127.0.0.1:4941",
            "advertise": null,
        });
        fs::write(&anchor, serde_json::to_vec(&legacy)?)?;
        let https = read_anchor(&anchor)?.context("旧登记未读回")?;
        assert_eq!(https.transport(), Transport::Https);
        assert_eq!(serde_json::to_value(&https)?, legacy);
        assert!(
            !https
                .serve_arguments()
                .iter()
                .any(|arg| arg == "--plaintext")
        );

        let plain = https.with_network(https.listen(), None, Transport::Plaintext)?;
        assert_ne!(https, plain, "仅修改传输也必须识别为实际变更");
        assert_eq!(plain.serve_arguments().last().unwrap(), "--plaintext");
        let plain = plain.with_network(
            plain.listen(),
            Some("http://node.internal:4941"),
            Transport::Plaintext,
        )?;
        let next_anchor = tmp.path().join("candidate.json");
        write_anchor(&next_anchor, &plain)?;
        assert_eq!(read_anchor(&next_anchor)?, Some(plain));
        let mut invalid = legacy;
        invalid["advertise"] = serde_json::json!("http://node.internal:4941");
        fs::write(&anchor, serde_json::to_vec(&invalid)?)?;
        assert!(read_anchor(&anchor).is_err(), "不从地址推断或降级传输");
        invalid["transport"] = serde_json::json!("automatic");
        fs::write(&anchor, serde_json::to_vec(&invalid)?)?;
        assert!(read_anchor(&anchor).is_err(), "不接受未知传输作为默认模式");
        Ok(())
    }
}
