use super::*;
use crate::{
    archive::policy::windows::{Target, directory_name},
    panel, state,
};
use sha2::{Digest, Sha256};
use windows_sys::Win32::System::SystemInformation::GetSystemDirectoryW;

pub(crate) const HELPER: &str = "--setup-windows-firewall";
pub(crate) const RETRY: &str = "请核对 Windows 防火墙本地规则、组策略及权限，再从「更新运行环境 → Windows 防火墙」应用或撤销。";
const PRELUDE: &str = r#"
$ErrorActionPreference = 'Stop'
$PSModuleAutoLoadingPreference = 'None'
$env:PSModulePath = $PSHOME + '\Modules'
"#;
const IMPORT: &str = r#"
try {
    Import-Module ($PSHOME + '\Modules\NetSecurity\NetSecurity.psd1')
} catch { exit 20 }
"#;
const SCRIPT: &str = include_str!("firewall.ps1");

// 提升后不读取安装目录、用户配置或脚本；从角色重新推导程序和规则名。
struct Rule {
    component: &'static str,
    root: String,
    program: PathBuf,
    name: String,
    listen: Option<SocketAddr>,
    existing_only: bool,
}

pub(crate) fn inbound(listen: SocketAddr) -> bool {
    !listen.ip().to_canonical().is_loopback()
}

impl Rule {
    fn new(
        target: Target,
        root: &Path,
        listen: Option<SocketAddr>,
        existing_only: bool,
    ) -> Result<Self> {
        let path = root
            .to_str()
            .context("安装目录不是有效 Unicode")?
            .replace('/', "\\");
        let root = directory_name(target, Path::new(&path))?;
        // Windows 防火墙支持程序路径中的 %变量%；不能把字面目录扩大到另一个程序。
        ensure!(
            listen.is_none() || root.matches('%').count() < 2,
            "安装目录可能被 Windows 防火墙解释为环境变量，无法安全限定程序"
        );
        let (component, dir) = match target {
            Target::Agent => (state::AGENT, Path::new(&root).join("bin")),
            Target::Panel => (panel::ID, PathBuf::from(&root)),
        };
        let program = dir.join(state::executable(component));
        let digest = Sha256::digest(program.to_string_lossy().to_lowercase().as_bytes());
        let name = format!("GSManager.Setup.v1.{component}.{digest:x}");
        if let Some(addr) = listen {
            ensure!(addr.port() != 0, "防火墙不能使用零端口");
            ensure!(
                !matches!(addr, SocketAddr::V6(v6) if v6.scope_id() != 0),
                "无法在防火墙规则中保留 IPv6 接口作用域，未扩大监听范围"
            );
        }
        Ok(Self {
            component,
            root,
            program,
            name,
            listen: listen.filter(|a| inbound(*a)),
            existing_only,
        })
    }

    fn parameters(&self) -> String {
        let mode = if self.existing_only { "sync" } else { "apply" };
        let endpoint = self
            .listen
            .map_or_else(|| "remove".into(), |a| a.to_string());
        // 目录已排除引号；盘符根的尾反斜杠在闭引号之前需加倍。
        let escape = if self.root.ends_with('\\') { "\\" } else { "" };
        format!(
            "{HELPER} {} \"{}{escape}\" {mode} {endpoint}",
            self.component, self.root
        )
    }

    fn parse(args: Vec<OsString>) -> Result<Self> {
        let [component, root, mode, endpoint] = args.as_slice() else {
            bail!("防火墙参数数量不符")
        };
        let target = match component.to_str() {
            Some(state::AGENT) => Target::Agent,
            Some(panel::ID) => Target::Panel,
            _ => bail!("未知防火墙目标"),
        };
        ensure!(mode == "sync" || mode == "apply", "未知防火墙操作");
        let listen = match endpoint.to_str() {
            Some("remove") => None,
            Some(address) => Some(address.parse().context("监听地址无效")?),
            None => bail!("无法读取监听地址"),
        };
        Self::new(target, Path::new(root), listen, mode == "sync")
    }

    fn command(&self, write: bool) -> Result<Command> {
        let mut buf = [0u16; 32768];
        let n = unsafe { GetSystemDirectoryW(buf.as_mut_ptr(), buf.len() as u32) } as usize;
        ensure!(n > 0 && n < buf.len(), "无法定位 Windows 系统目录");
        let system = PathBuf::from(OsString::from_wide(&buf[..n]));
        let windows = system.parent().context("系统目录无效")?;
        let ps = system.join(r"WindowsPowerShell\v1.0");
        let mut command = Command::new(ps.join("powershell.exe"));
        command
            .creation_flags(CREATE_NO_WINDOW)
            .current_dir(&system)
            .env_clear()
            .env("SystemRoot", windows)
            .env("windir", windows)
            .env("PATH", &system)
            .env("PSModulePath", ps.join("Modules"))
            .env("GSM_RULE", &self.name)
            .env("GSM_PROGRAM", &self.program)
            .env("GSM_COMPONENT", self.component)
            .env("GSM_WRITE", if write { "1" } else { "0" })
            .env("GSM_SYNC", if self.existing_only { "1" } else { "0" })
            .args(["-NoLogo", "-NoProfile", "-NonInteractive", "-Command"]);
        if let Some(addr) = self.listen {
            let ip = addr.ip().to_canonical();
            let address = match ip {
                std::net::IpAddr::V4(v4) if v4.is_unspecified() => "0.0.0.0/0".into(),
                std::net::IpAddr::V6(v6) if v6.is_unspecified() => "Any".into(),
                _ => ip.to_string(),
            };
            command
                .env("GSM_ADDRESS", address)
                .env("GSM_PORT", addr.port().to_string());
        }
        Ok(command)
    }

    fn run(&self, write: bool) -> Result<u8> {
        let mut child = self
            .command(write)?
            .arg(format!(
                "{PRELUDE}{IMPORT}{SCRIPT}\nexit (Invoke-GsmFirewall)"
            ))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .context("无法启动系统 Windows PowerShell")?;
        if !wait(child.as_raw_handle(), Duration::from_secs(50))? {
            child
                .kill()
                .context("防火墙操作超时且无法终止，请先核对实际规则")?;
            child.wait()?;
            bail!("防火墙操作超时，规则状态不明，请先核对实际规则");
        }
        let code = child.wait()?.code().context("防火墙操作中断")?;
        u8::try_from(code).context("系统 PowerShell 异常退出")
    }
}

pub(crate) fn elevated(args: impl Iterator<Item = OsString>) -> Result<u8> {
    ensure!(is_admin()?, "未获防火墙管理员权限");
    Rule::parse(args.collect())?.run(true)
}

// 调用方持有安装锁。先以当前用户核对；子进程重读策略及规则，不复用提权前的判断。
pub(crate) fn reconcile(
    target: Target,
    root: &Path,
    listen: Option<SocketAddr>,
    existing_only: bool,
) -> Result<()> {
    let rule = Rule::new(target, root, listen, existing_only)?;
    let admin = is_admin()?;
    let mut code = u32::from(rule.run(admin)?);
    if !admin && code == 10 {
        code = elevated_setup("Windows 防火墙", &rule.parameters())?;
    }
    let message = match code {
        11 => "受管 TCP 入站规则已在本地和有效策略中核对；不代表外部网络可达。",
        12 => "已核对无本部署受管入站规则。",
        13 => "所有配置文件的防火墙均已关闭，未新增规则，已核对无本部署旧规则。",
        14 => "无已有受管规则，未新增；如需放通，请从「更新运行环境 → Windows 防火墙」应用。",
        15 => "受管规则已核对，当前网络未启用相应配置文件；切换到相应网络配置后才适用。",
        20 => bail!("系统 NetSecurity 模块加载失败"),
        21 => bail!("无法核对防火墙配置文件或读取策略，请检查防火墙服务和权限"),
        22 => bail!("存在同名规则，归属或规则内容不匹配，未覆盖：{}", rule.name),
        23 => bail!("防火墙写入或撤销失败，请检查权限和系统策略：{}", rule.name),
        24 => bail!(
            "本地或有效策略读回未通过，规则可能已变更或未生效：{}",
            rule.name
        ),
        25 => bail!("组策略禁止部分或全部配置文件使用本地入站规则，仅协调允许使用的配置文件"),
        26 => bail!("系统拒绝访问 Windows 防火墙"),
        _ => bail!("防火墙操作未确认，系统返回代码 {code}，请先核对实际规则"),
    };
    println!("Windows 防火墙（{}）：{message}", rule.component);
    Ok(())
}

pub(crate) fn after_commit(target: Target, root: &Path, listen: SocketAddr, existing_only: bool) {
    if let Err(error) = reconcile(target, root, Some(listen), existing_only) {
        eprintln!("Windows 防火墙警告：{error:#}。组件及监听配置已保留。{RETRY}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_registered_program_and_listener_are_passed_as_data() -> Result<()> {
        let root = Path::new(r"E:\目录 & $() '100%！");
        let make = |target, address: &str| Rule::new(target, root, Some(address.parse()?), false);
        let panel = make(Target::Panel, "[::]:2061")?;
        let agent = make(Target::Agent, "[::]:2061")?;
        assert_eq!(panel.program, root.join("gsm-panel.exe"));
        assert_eq!(agent.program, root.join(r"bin\gsm-agent.exe"));
        assert_ne!(agent.name, panel.name);
        assert_ne!(
            agent.name,
            Rule::new(Target::Agent, Path::new(r"E:\other"), None, false)?.name
        );
        for (socket, address) in [
            ("[::]:2061", Some("Any")),
            ("0.0.0.0:2061", Some("0.0.0.0/0")),
            ("[2001:db8::42]:2061", Some("2001:db8::42")),
            ("[::ffff:192.0.2.1]:2061", Some("192.0.2.1")),
            ("127.0.0.2:2061", None),
            ("[::1]:2061", None),
            ("[::ffff:127.0.0.1]:2061", None),
        ] {
            let rule = make(Target::Agent, socket)?;
            assert_eq!(rule.name, agent.name);
            let cmd = rule.command(false)?;
            let get = |key: &str| cmd.get_envs().find(|(k, _)| *k == key).and_then(|(_, v)| v);
            assert_eq!(get("GSM_ADDRESS"), address.map(OsStr::new));
            assert_eq!(get("GSM_PORT"), address.map(|_| OsStr::new("2061")));
            assert_eq!(get("GSM_PROGRAM"), Some(agent.program.as_os_str()));
            assert!(
                cmd.get_args()
                    .all(|arg| !arg.to_string_lossy().contains("$()"))
            );
        }
        assert!(make(Target::Panel, "[fe80::1%4]:2061").is_err());
        assert!(make(Target::Panel, "0.0.0.0:0").is_err());
        Ok(())
    }

    #[test]
    fn elevation_accepts_closed_arguments_only() -> Result<()> {
        let parse = |args: &[&str]| Rule::parse(args.iter().map(OsString::from).collect());
        let args = ["gsm-agent", r"D:\", "apply", "192.0.2.1:5012"];
        let rule = parse(&args)?;
        assert!(rule.parameters().contains(r#""D:\\" apply "#));
        assert_eq!(rule.program, Path::new(r"D:\bin\gsm-agent.exe"));
        assert!(parse(&["other", args[1], args[2], args[3]]).is_err());
        for bad in [r"D:\x\..\y", r#"D:\abc"xyz"#, r"D:\%TEMP%", r"relative"] {
            assert!(parse(&[args[0], bad, args[2], args[3]]).is_err());
        }
        assert!(parse(&[args[0], args[1], "execute", args[3]]).is_err());
        assert!(parse(&[args[0], args[1], args[2], "192.0.2.1:5012;dir"]).is_err());
        assert!(parse(&[args[0], args[1], args[2], args[3], "extra"]).is_err());
        Ok(())
    }

    #[test]
    fn isolated_policy_and_rule_reconciliation() -> Result<()> {
        // 禁用自动加载且不导入 NetSecurity。所有防火墙命令均为内存夹具。
        let rule = Rule::new(
            Target::Panel,
            Path::new(r"D:\中文 & $() '"),
            Some("192.0.2.4:7822".parse()?),
            false,
        )?;
        let fixture = include_str!("firewall_tests.ps1");
        let output = rule
            .command(false)?
            .arg(format!("{PRELUDE}{SCRIPT}\n{fixture}"))
            .output()?;
        ensure!(
            output.status.success() && output.stdout.starts_with(b"OK"),
            "内存防火墙测试失败：{} {} {}",
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(())
    }
}
