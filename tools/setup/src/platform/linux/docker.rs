//! 只有本机管理员菜单在持有安装锁时调用；不从节点协议或组件升级进入。
use super::*;
use crate::platform::docker_plan::{self, Plan};
use serde_json::{Value, json};
use std::io::Write;

const CONFIG: &str = "/etc/docker/daemon.json";
const RECORDS: &str = "/etc/gsm-agent-setup";
const SOCKET: &str = "unix:///run/docker.sock";
pub(crate) const OFFICIAL_INSTALL_COMMAND: &str =
    "bash <(curl -sSL https://linuxmirrors.cn/docker.sh)";

pub(crate) fn ensure_installable() -> Result<()> {
    preflight(true)
}

/// 首装仅在最终确认后调用；脚本自行处理软件源、软件包和 Docker 服务。
pub(crate) fn install_official() -> Result<super::runtime::Engine> {
    require_admin()?;
    ensure!(
        tool("curl").is_ok(),
        "缺少系统命令 curl，无法下载 LinuxMirrors 安装脚本"
    );
    preflight(true).context("Docker 安装前核对未通过，未运行安装脚本")?;
    println!("执行：{OFFICIAL_INSTALL_COMMAND}");
    let status = Command::new(tool("bash")?)
        .arg("-c")
        .arg(OFFICIAL_INSTALL_COMMAND)
        .status()
        .context("无法启动 LinuxMirrors Docker 安装脚本")?;
    ensure!(
        status.success(),
        "LinuxMirrors Docker 安装脚本执行失败（{status}）；请查看上方脚本输出，核对网络、软件源和系统权限后重试；不会自动卸载已安装的软件包"
    );
    super::runtime::running_engine()
        .context("LinuxMirrors 脚本已结束，但未检测到可用的 Docker Engine；请检查脚本输出与 Docker 服务后重试")
}

fn packages() -> Result<(bool, Vec<String>)> {
    let release = fs::read_to_string("/etc/os-release")?;
    let id = release
        .lines()
        .find_map(|line| line.strip_prefix("ID="))
        .context("无法核验 Linux 发行版")?
        .trim_matches('"');
    let apt = match id {
        "debian" | "ubuntu" => true,
        "centos" | "rhel" | "rocky" | "almalinux" | "fedora" => false,
        _ => bail!("无法确认此发行版的软件包和服务布局；不接管，请保留管理员安装方式"),
    };
    let out = if apt {
        checked(
            "dpkg-query",
            &["-W", "-f=${db:Status-Abbrev} ${Package}\\n"],
        )?
    } else {
        checked("rpm", &["-qa", "--qf", "%{NAME}\\n"])?
    };
    let text = String::from_utf8(out.stdout)?;
    let names = text
        .lines()
        .filter_map(|s| {
            if apt {
                s.strip_prefix("ii ").map(str::trim)
            } else {
                Some(s)
            }
        })
        .map(str::to_owned)
        .collect::<Vec<_>>();
    ensure!(!names.is_empty(), "无法确认系统包状态，未执行 Docker 维护");
    Ok((apt, names))
}
fn service_check(install: bool) -> Result<()> {
    let out = systemctl(&[
        "show",
        "docker.service",
        "-p",
        "LoadState",
        "-p",
        "FragmentPath",
        "-p",
        "DropInPaths",
        "-p",
        "ExecStart",
    ])?;
    let text = String::from_utf8(out.stdout)?;
    let field = |name: &str| text.lines().find_map(|s| s.strip_prefix(name));
    ensure!(
        field("DropInPaths=") == Some(""),
        "Docker 存在额外 systemd 配置，无法确定实际生效配置，不接管"
    );
    if install {
        ensure!(
            field("LoadState=") == Some("not-found") && field("FragmentPath=") == Some(""),
            "已经存在 Docker 服务，请勿重新安装"
        );
    } else {
        ensure!(
            field("LoadState=") == Some("loaded")
                && matches!(
                    field("FragmentPath="),
                    Some(
                        "/usr/lib/systemd/system/docker.service"
                            | "/lib/systemd/system/docker.service"
                    )
                )
                && field("ExecStart=").is_some_and(|s| s.contains("path=/usr/bin/dockerd ")
                    && !s.contains("--config-file")
                    && !s.contains("--registry-mirror")),
            "未确认标准 Docker CE systemd 服务或使用自定义配置，不接管"
        );
        systemctl(&["is-active", "--quiet", "docker.service"])
            .context("Docker 服务未运行，请先检查本机服务再重试")?;
    }
    Ok(())
}
fn preflight(install: bool) -> Result<()> {
    require_admin()?;
    manager()?;
    if Path::new(RECORDS).try_exists()? {
        verify_dir(Path::new(RECORDS))?;
    }
    let (apt, names) = packages()?;
    if install {
        ensure!(
            !names.iter().any(|s| s.starts_with("docker")
                || s.starts_with("moby-")
                || matches!(
                    s.as_str(),
                    "podman" | "podman-docker" | "runc" | "containerd" | "containerd.io"
                )),
            "已有容器包；避免卸载或升级现有运行环境，请使用已有引擎或由管理员核对"
        );
        for name in ["docker", "dockerd"] {
            ensure!(tool(name).is_err(), "已发现 {name}，不会覆盖安装")
        }
        for p in [
            "/run/docker.sock",
            "/var/lib/docker",
            "/var/lib/containerd",
            "/etc/containerd/config.toml",
            "/etc/apt/keyrings/docker.asc",
            "/etc/apt/sources.list.d/docker.list",
            "/etc/apt/sources.list.d/docker.sources",
            "/etc/yum.repos.d/docker-ce.repo",
            "/etc/systemd/system/docker.socket",
            "/usr/lib/systemd/system/docker.socket",
        ] {
            ensure!(
                matches!(fs::symlink_metadata(p),Err(e) if e.kind()==io::ErrorKind::NotFound),
                "已有 {p} 或无法核实归属，停止首装；请检查现有运行环境"
            )
        }
        let repo = if apt {
            "/etc/apt/sources.list.d"
        } else {
            "/etc/yum.repos.d"
        };
        verify_dir(Path::new(repo))?;
        if apt && Path::new("/etc/apt/keyrings").try_exists()? {
            verify_dir(Path::new("/etc/apt/keyrings"))?;
        }
    } else {
        ensure!(
            ["docker-ce", "docker-ce-cli"]
                .iter()
                .all(|pkg| names.iter().any(|s| s == pkg)),
            "无法确认 LinuxMirrors 支持的 Docker CE 与 CLI 包，保留现有安装"
        );
    }
    service_check(install)
}
fn current() -> Result<Option<Vec<u8>>> {
    let dir = Path::new("/etc/docker");
    if let Err(e) = fs::symlink_metadata(dir) {
        if e.kind() == io::ErrorKind::NotFound {
            return Ok(None);
        }
        return Err(e.into());
    }
    verify_dir(dir)?;
    let m = match fs::symlink_metadata(CONFIG) {
        Ok(m) => m,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    ensure!(
        m.is_file()
            && m.uid() == 0
            && m.gid() == 0
            && m.nlink() == 1
            && m.mode() & 0o022 == 0
            && m.len() <= 1024 * 1024,
        "daemon.json 的类型、归属或权限不便安全维护，未更改"
    );
    Ok(Some(fs::read(CONFIG)?))
}
fn live() -> Result<Vec<String>> {
    let info = checked(
        "docker",
        &[
            "--host",
            SOCKET,
            "info",
            "--format",
            "{{json .RegistryConfig.Mirrors}}",
        ],
    )?;
    Ok(serde_json::from_slice::<Option<Vec<String>>>(&info.stdout)?.unwrap_or_default())
}
fn actual(plan: &Plan) -> Result<()> {
    service_check(false)?;
    let urls = live()?;
    ensure!(
        urls.len() == plan.mirrors.len()
            && plan.mirrors.iter().all(|s| urls
                .iter()
                .any(|v| v.trim_end_matches('/').eq_ignore_ascii_case(s))),
        "Docker Engine 实际镜像加速器与计划不符"
    );
    Ok(())
}
fn fetch_and_run(dir: &Path, plan: &Plan) -> Result<()> {
    let raw = if tool("curl").is_ok() {
        checked(
            "curl",
            &[
                "-q",
                "-fsS",
                "--proto",
                "=https",
                "--max-time",
                "90",
                "--max-filesize",
                "524288",
                docker_plan::URL,
            ],
        )?
    } else {
        checked(
            "wget",
            &[
                "--no-config",
                "--https-only",
                "--max-redirect=0",
                "-T",
                "90",
                "-t",
                "1",
                "-O",
                "-",
                docker_plan::URL,
            ],
        )?
    };
    let script = docker_plan::reviewed(&raw.stdout)?;
    let path = dir.join("install.sh");
    fs::write(&path, script)?;
    let status = Command::new(tool("bash")?)
        .arg(&path)
        .args(&plan.args)
        .current_dir(dir)
        .env_clear()
        .env("PATH", "/usr/sbin:/usr/bin:/sbin:/bin")
        .env("HOME", dir)
        .env("DEBIAN_FRONTEND", "noninteractive")
        .env("LANG", "C.UTF-8")
        .env("TERM", "dumb")
        .stdin(Stdio::null())
        .status()?;
    ensure!(
        status.success(),
        "LinuxMirrors 运行失败（{status}），请核实软件包状态再重试；未提交 daemon.json"
    );
    let staged: Value = serde_json::from_slice(
        &fs::read(dir.join("staged/daemon.json")).context("脚本没有生成预期的镜像配置")?,
    )?;
    ensure!(
        staged == json!({"registry-mirrors":plan.mirrors}),
        "脚本输出与计划不一致，未更改 daemon.json"
    );
    Ok(())
}
fn stage(bytes: &[u8], mode: u32) -> Result<tempfile::NamedTempFile> {
    let mut temp = tempfile::NamedTempFile::new_in("/etc/docker")?;
    temp.write_all(bytes)?;
    temp.as_file()
        .set_permissions(fs::Permissions::from_mode(mode))?;
    temp.as_file().sync_all()?;
    Ok(temp)
}
fn preview(ce: Option<&str>, mirror: &str) -> Result<(Option<Vec<u8>>, Value, Plan)> {
    preflight(ce.is_some())?;
    let prior = current()?;
    ensure!(
        ce.is_none() || prior.is_none(),
        "已有 daemon.json 但未核实对应服务，不接管"
    );
    let cfg: Value = prior
        .as_deref()
        .map(serde_json::from_slice)
        .transpose()
        .context("现有 daemon.json 无法解析，未更改")?
        .unwrap_or_else(|| json!({}));
    let plan = Plan::new(ce, mirror, cfg.clone())?;
    Ok((prior, cfg, plan))
}

pub(crate) struct Online {
    pub ce: Option<String>,
    pub mirror: String,
    prior: Option<Vec<u8>>,
}

impl Online {
    pub fn new(ce: Option<String>, mirror: String) -> Result<Self> {
        let prior = preview(ce.as_deref(), &mirror)?.0;
        Ok(Self { ce, mirror, prior })
    }
    pub fn execute(&self) -> Result<()> {
        ensure!(
            self.prior == current()?,
            "Docker 配置已改变，请重新确认镜像设置"
        );
        maintain_locked(self)
    }
}

fn apply(online: &Online, log: &mut fs::File) -> Result<()> {
    let (prior, cfg, plan) = preview(online.ce.as_deref(), &online.mirror)?;
    ensure!(
        prior == online.prior,
        "Docker 配置已改变，请重新确认镜像设置"
    );
    if !plan.install {
        live().context("无法访问系统 Docker Engine，未更改配置")?;
        if plan.config == cfg {
            actual(&plan)?;
            println!("镜像源已存在并生效，未重启 Docker。");
            return Ok(());
        }
    }
    let mode = if prior.is_some() {
        fs::metadata(CONFIG)?.mode() & 0o777
    } else {
        0o600
    };
    if let Some(bytes) = &prior {
        let mut backup = tempfile::Builder::new()
            .prefix("daemon-backup-")
            .tempfile_in(RECORDS)?;
        backup.write_all(bytes)?;
        backup.as_file().sync_all()?;
        let (_, path) = backup.keep()?;
        println!("原始配置已备份至 {}", path.display());
        writeln!(log, "备份 {}", path.display())?;
    }
    writeln!(log, "计划：{:?}", plan.args)?;
    log.sync_all()?;
    let dir = tempfile::Builder::new()
        .prefix("docker-")
        .tempdir_in(RECORDS)?;
    fetch_and_run(dir.path(), &plan)?;
    if plan.install {
        systemctl(&["daemon-reload"])?;
        systemctl(&["enable", "--now", "docker.service"])?;
        service_check(false)?;
    }
    create_dir(Path::new("/etc/docker"), 0o755)?;
    let next = serde_json::to_vec_pretty(&plan.config)?;
    let temp = stage(&next, mode)?;
    checked(
        "dockerd",
        &[
            "--validate",
            "--config-file",
            temp.path().to_str().context("配置暂存路径无效")?,
        ],
    )
    .context("Docker 未通过候选配置校验，未提交")?;
    ensure!(
        current()? == prior,
        "管理员已修改 Docker 配置，未覆盖，请重新核对"
    );
    if prior.is_some() {
        temp.persist(CONFIG)?;
    } else {
        temp.persist_noclobber(CONFIG)?;
    }
    let result = systemctl(&["restart", "docker.service"])
        .and_then(|_| actual(&plan))
        .and_then(|_| {
            ensure!(
                current()?.as_ref() == Some(&next),
                "Docker 配置已被其它操作修改"
            );
            Ok(())
        });
    if let Err(e) = result {
        ensure!(
            current()?.as_ref() == Some(&next),
            "验证失败：{e:#}；配置已变化，保留现场，不覆盖管理员更改"
        );
        if let Some(old) = prior {
            stage(&old, mode)?.persist(CONFIG)?;
        } else {
            fs::remove_file(CONFIG)?;
        }
        systemctl(&["restart", "docker.service"])
            .context("已还原镜像配置，但原服务启动失败，请检查本机服务日志")?;
        return Err(e).context("镜像配置未生效，已恢复原配置；不卸载已安装软件，请核对后重试");
    }
    Ok(())
}

fn maintain_locked(online: &Online) -> Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    require_admin()?;
    verify_dir(Path::new(RECORDS))?;
    let mut log = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(Path::new(RECORDS).join("docker-maintenance.log"))?;
    writeln!(
        log,
        "{:?} 本机管理员：{}",
        std::time::SystemTime::now(),
        if online.ce.is_some() {
            "安装 Docker"
        } else {
            "添加加速器"
        }
    )?;
    let result = apply(online, &mut log);
    if writeln!(
        log,
        "{}",
        if result.is_ok() {
            "Engine 与镜像配置已核验"
        } else {
            "未完成，请核对本机状态"
        }
    )
    .and_then(|_| log.sync_all())
    .is_err()
    {
        eprintln!("本机 Docker 维护结果未能写入日志，不要因此重复执行操作")
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn official_install_uses_the_requested_linuxmirrors_command() {
        assert_eq!(
            OFFICIAL_INSTALL_COMMAND,
            "bash <(curl -sSL https://linuxmirrors.cn/docker.sh)"
        );
    }
}
