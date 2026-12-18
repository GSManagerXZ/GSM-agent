use super::*;
use std::os::unix::fs::FileTypeExt;

const DOCKER_SOCKET: &str = "/run/docker.sock";
const DOCKER_GROUP: &str = "docker";
pub(super) const DOCKER_DIRECTIVE: &str = "SupplementaryGroups=docker\n";

pub(super) fn docker_gid() -> Result<Option<u32>> {
    let out = invoke("getent", &["group", DOCKER_GROUP])?;
    if out.status.code() == Some(2) {
        return Ok(None);
    }
    ensure!(
        out.status.success(),
        "无法核对系统 Docker 组（{}）",
        out.status
    );
    let text = String::from_utf8(out.stdout)?;
    let fields: Vec<_> = text.trim_end().split(':').collect();
    ensure!(
        fields.len() == 4 && fields[0] == DOCKER_GROUP,
        "系统 Docker 组返回无效记录"
    );
    let gid: u32 = fields[2].parse().context("系统 Docker 组没有有效 GID")?;
    ensure!(gid != 0, "拒绝为服务授予 GID 0");
    Ok(Some(gid))
}

fn standard_socket(meta: &fs::Metadata, docker_gid: Option<u32>) -> bool {
    meta.file_type().is_socket()
        && meta.uid() == 0
        && docker_gid == Some(meta.gid())
        && meta.mode() & 0o020 != 0
        && meta.mode() & 0o002 == 0
}

pub(in crate::platform) fn plan(enabled: bool) -> Result<super::RuntimePlan> {
    let (gid, note) = if !enabled {
        (
            None,
            "将撤销安装器授予 Agent 的 Docker 附加组；不卸载 Docker 或删除容器、镜像及数据。",
        )
    } else {
        let socket = Path::new(DOCKER_SOCKET);
        verify_dir(socket.parent().context("Docker socket 没有父目录")?)?;
        match fs::symlink_metadata(socket) {
            Ok(meta) => {
                let gid = docker_gid()?;
                if standard_socket(&meta, gid) {
                    (
                        gid,
                        "为 GSManager Agent 服务配置默认 Docker Engine 的附加组，不更改 socket 或账号组成员。",
                    )
                } else {
                    (
                        None,
                        "默认 Docker socket 不是可核验的 root:docker 套接字；不授予 Docker 组权限，保留管理员自行配置的访问方式。",
                    )
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => (
                None,
                "未发现默认 Docker Engine socket；未授权。请检查服务或在本机「Docker 运行环境」中明确选择安装。",
            ),
            Err(error) => return Err(error).context("无法检查默认 Docker socket"),
        }
    };
    Ok(super::RuntimePlan {
        docker_gid: gid,
        note,
    })
}

pub(crate) fn existing_access(service: &Service) -> Result<bool> {
    let plan = plan(true)?;
    Ok(plan.grants_docker() && registered_docker(service)? && service.check_runtime(plan, true)?)
}

#[derive(PartialEq, Eq)]
pub(crate) struct Engine {
    pub plan: RuntimePlan,
    socket: (u64, u64),
    process: (u32, u64),
    id: String,
    pub version: String,
}

fn active_process() -> Result<(u32, u64)> {
    let result = systemctl(&[
        "show",
        "docker.service",
        "-p",
        "ActiveState,SubState,MainPID,ExecMainStartTimestampMonotonic",
    ])?;
    let text = String::from_utf8(result.stdout)?;
    let field = |key| text.lines().find_map(|line| line.strip_prefix(key));
    ensure!(
        field("ActiveState=") == Some("active") && field("SubState=") == Some("running"),
        "Docker 服务未运行（{}）；不连接空闲套接字，也不启动服务",
        field("SubState=").unwrap_or("状态未知")
    );
    let pid = field("MainPID=")
        .and_then(|s| s.parse::<u32>().ok())
        .filter(|p| *p > 1)
        .context("无法核实运行中 Docker 服务的主进程")?;
    ensure!(
        fs::read_link(format!("/proc/{pid}/exe"))?
            .file_name()
            .is_some_and(|s| s == "dockerd"),
        "无法核实 Docker 服务主进程为 dockerd"
    );
    let start = field("ExecMainStartTimestampMonotonic=")
        .and_then(|s| s.parse::<u64>().ok())
        .filter(|t| *t > 0)
        .context("无法核实 Docker 服务启动标识")?;
    // docker.socket 单独监听时连接会触发启动。要求运行中的进程本身已持有此监听句柄。
    let listeners = fs::read_to_string("/proc/net/unix")?
        .lines()
        .filter_map(|line| {
            let fields = line.split_whitespace().collect::<Vec<_>>();
            (fields.len() == 8
                && fields[3] == "00010000"
                && matches!(fields[7], DOCKER_SOCKET | "/var/run/docker.sock"))
            .then(|| format!("socket:[{}]", fields[6]))
        })
        .collect::<Vec<_>>();
    ensure!(
        listeners.len() == 1
            && fs::read_dir(format!("/proc/{pid}/fd"))?
                .flatten()
                .any(|entry| fs::read_link(entry.path())
                    .is_ok_and(|path| path == Path::new(&listeners[0]))),
        "未能核实 dockerd 正在监听默认套接字，不触发按需启动"
    );
    Ok((pid, start))
}

fn engine_response(response: &[u8]) -> Result<(&str, &[u8])> {
    let end = response
        .windows(4)
        .position(|s| s == b"\r\n\r\n")
        .context("Docker Engine 响应头不完整")?;
    ensure!(
        response.starts_with(b"HTTP/1.0 200 ") || response.starts_with(b"HTTP/1.1 200 "),
        "Docker Engine 拒绝读取运行信息"
    );
    Ok((std::str::from_utf8(&response[..end])?, &response[end + 4..]))
}

fn engine_version(response: &[u8], ping: &str) -> Result<(String, u16)> {
    let data: serde_json::Value = serde_json::from_slice(engine_response(response)?.1)
        .context("Docker Engine 版本响应无效")?;
    let api = |name: &str| -> Result<u16> {
        data[name]
            .as_str()
            .and_then(|s| s.strip_prefix("1."))
            .and_then(|s| s.parse().ok())
            .context("Docker Engine 未返回可识别的 API 版本")
    };
    let (min, max) = (api("MinAPIVersion")?, api("ApiVersion")?);
    ensure!(data["ApiVersion"] == ping, "Docker Engine 探测与版本不一致");
    // 与 process.docker 当前支持的 API 区间一致。
    ensure!(
        min.max(43) <= max.min(44),
        "Docker Engine API 1.{min}–1.{max} 与插件支持的 1.43–1.44 不兼容"
    );
    ensure!(data["Os"] == "linux", "未确认 Linux Docker Engine");
    Ok((
        data["Version"]
            .as_str()
            .filter(|s| !s.trim().is_empty())
            .context("Docker Engine 未报告版本")?
            .into(),
        max.min(44),
    ))
}

fn probe(path: &str, deadline: std::time::Instant) -> Result<Vec<u8>> {
    use socket2::{Domain, SockAddr, Socket, Type};
    use std::{
        io::{Read, Write},
        time::Instant,
    };
    let socket = Socket::new(Domain::UNIX, Type::STREAM, None)?;
    // Linux 本机 Unix socket 队列满时非阻塞 connect 返回 EAGAIN，不能无限等待。
    socket.set_nonblocking(true)?;
    socket.connect(&SockAddr::unix(DOCKER_SOCKET)?)?;
    socket.set_nonblocking(false)?;
    let mut stream = std::os::unix::net::UnixStream::from(socket);
    stream.set_write_timeout(Some(
        deadline
            .checked_duration_since(Instant::now())
            .context("读取 Docker Engine 超时")?,
    ))?;
    write!(
        stream,
        "GET {path} HTTP/1.0\r\nHost: localhost\r\nConnection: close\r\n\r\n"
    )?;
    let mut response = Vec::new();
    let mut buf = [0; 4096];
    loop {
        stream.set_read_timeout(Some(
            deadline
                .checked_duration_since(Instant::now())
                .context("读取 Docker Engine 超时")?,
        ))?;
        let n = stream.read(&mut buf)?;
        if n == 0 {
            break;
        }
        ensure!(response.len() + n <= 1024 * 1024, "Docker 运行信息响应过大");
        response.extend_from_slice(&buf[..n]);
    }
    Ok(response)
}

pub(crate) fn running_engine() -> Result<Engine> {
    let plan = plan(true)?;
    ensure!(plan.grants_docker(), "{}", plan.note);
    let socket = || -> Result<_> {
        let m = fs::symlink_metadata(DOCKER_SOCKET)?;
        ensure!(
            standard_socket(&m, plan.docker_gid)
                && fs::canonicalize("/var/run/docker.sock")? == Path::new(DOCKER_SOCKET),
            "插件默认套接字与核实的 root:docker 套接字不符"
        );
        // 存在扩展 ACL 时组模式位可能仅代表掩码，不能据此认定 docker 组可写。
        let acl = unsafe {
            libc::lgetxattr(
                c"/run/docker.sock".as_ptr(),
                c"system.posix_acl_access".as_ptr(),
                std::ptr::null_mut(),
                0,
            )
        };
        ensure!(
            acl < 0
                && matches!(
                    io::Error::last_os_error().raw_os_error(),
                    Some(libc::ENODATA | libc::EOPNOTSUPP)
                ),
            "无法从默认 Docker 套接字 ACL 核实补充组写权限"
        );
        Ok((m.dev(), m.ino()))
    };
    let identity = socket()?;
    let process = active_process()?;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    let get = |path: &str| -> Result<_> {
        ensure!(
            socket()? == identity && active_process()? == process,
            "Docker 服务或套接字已变化"
        );
        probe(path, deadline).with_context(|| format!("限时读取本机 Docker Engine {path} 失败"))
    };
    let ping = get("/_ping")?;
    let (headers, body) = engine_response(&ping)?;
    ensure!(body == b"OK", "Docker Engine 健康检查未通过");
    let ping_api = headers
        .lines()
        .filter_map(|s| s.split_once(':'))
        .find(|(k, _)| k.eq_ignore_ascii_case("API-Version"))
        .context("Docker Engine 健康检查未报告 API 版本")?
        .1
        .trim();
    let (version, api) = engine_version(&get("/version")?, ping_api)?;
    let info: serde_json::Value =
        serde_json::from_slice(engine_response(&get(&format!("/v1.{api}/info"))?)?.1)
            .context("Docker Engine 运行信息响应无效")?;
    let id = info["ID"]
        .as_str()
        .filter(|s| {
            !s.is_empty()
                && s.len() <= 256
                && !s.chars().any(|c| c.is_control() || c.is_whitespace())
        })
        .context("Docker Engine 未报告有效 ID")?
        .to_owned();
    ensure!(
        info["OSType"] == "linux" && info["ServerVersion"] == version,
        "Docker Engine 运行信息和版本不符"
    );
    ensure!(
        socket()? == identity && active_process()? == process,
        "Docker Engine 在检查期间发生变化"
    );
    Ok(Engine {
        plan,
        socket: identity,
        process,
        id,
        version,
    })
}

pub(in crate::platform) fn resync(service: &Service) -> Result<bool> {
    require_admin()?;
    let registration = unit_registration(anchor()?.as_ref())?;
    ensure!(
        registration.as_ref() == Some(service),
        "缺少匹配的已安装 Agent 单元；请先修复安装登记"
    );
    let info = properties()?;
    ensure!(
        info.get("LoadState")
            .is_some_and(|state| state == "loaded" || state == "not-found")
            && info
                .get("FragmentPath")
                .is_some_and(|source| source.is_empty() || source == UNIT)
            && info.get("DropInPaths").is_none_or(String::is_empty),
        "systemd 加载了其他来源或额外配置；不会修改管理员的单元"
    );
    if info
        .get("NeedDaemonReload")
        .is_some_and(|value| value == "yes")
        || info
            .get("LoadState")
            .is_some_and(|state| state == "not-found")
    {
        systemctl(&["daemon-reload"])?;
    }
    ensure!(owned(service)?.is_some(), "无法确认已安装的 Agent 单元");
    registered_docker(service)
}

pub(in crate::platform) fn configure(service: &Service, grant: bool) -> Result<()> {
    let prior = resync(service)?;
    if prior == grant {
        return Ok(());
    }
    ensure!(
        matches!(owned(service)?, Some(Status::Stopped | Status::Failed(_))),
        "必须先停止 Agent 才能更新服务凭据"
    );
    let previous = fs::read_to_string(UNIT)?;
    let next = gated_agent_unit(
        &render_agent_unit(service, true, grant)?,
        gate_enabled(&previous),
    );
    replace_unit_content(&next)?;
    if let Err(error) = resync(service) {
        replace_unit_content(&previous)?;
        resync(service).context("恢复原服务配置后未确认 systemd 已加载")?;
        return Err(error).context("未更新服务凭据，已恢复原单元");
    }
    Ok(())
}

fn groups_include(status: &str, gid: u32) -> Result<bool> {
    let groups = status
        .lines()
        .find_map(|line| line.strip_prefix("Groups:"))
        .context("无法从服务进程确认实际附加组")?;
    Ok(groups
        .split_whitespace()
        .any(|entry| entry.parse() == Ok(gid)))
}

pub(in crate::platform) fn effective(
    pid: u32,
    grant: bool,
    plan: super::RuntimePlan,
) -> Result<bool> {
    let gid = match plan.docker_gid {
        Some(gid) => Some(gid),
        None => docker_gid()?,
    };
    if let Some(gid) = gid {
        return Ok(
            groups_include(&fs::read_to_string(format!("/proc/{pid}/status"))?, gid)? == grant,
        );
    }
    Ok(!grant)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixListener;

    #[test]
    fn engine_response_must_be_linux_successful_and_compatible() -> Result<()> {
        let response = |min, max| {
            format!(
                "HTTP/1.0 200 OK\r\n\r\n{{\"Version\":\"29.0\",\"Os\":\"linux\",\"MinAPIVersion\":\"1.{min}\",\"ApiVersion\":\"1.{max}\"}}"
            )
        };
        assert_eq!(
            engine_version(response(43, 52).as_bytes(), "1.52")?,
            ("29.0".into(), 44)
        );
        assert!(engine_version(response(45, 52).as_bytes(), "1.52").is_err());
        assert!(engine_version(response(41, 42).as_bytes(), "1.42").is_err());
        assert!(engine_version(response(43, 52).as_bytes(), "1.44").is_err());
        assert!(engine_response(b"HTTP/1.1 403 Forbidden\r\n\r\n").is_err());
        Ok(())
    }

    #[test]
    fn only_authorizes_a_standard_socket_with_the_docker_gid() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("docker.sock");
        let _listener = UnixListener::bind(&path)?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o660))?;
        let meta = fs::symlink_metadata(&path)?;
        assert_eq!(standard_socket(&meta, Some(meta.gid())), meta.uid() == 0);
        assert!(!standard_socket(&meta, Some(meta.gid() ^ 1)));
        assert!(!standard_socket(&meta, None));
        fs::set_permissions(&path, fs::Permissions::from_mode(0o662))?;
        assert!(!standard_socket(
            &fs::symlink_metadata(path)?,
            Some(meta.gid())
        ));
        let file = dir.path().join("not-a-socket");
        fs::write(&file, b"sentinel")?;
        assert!(!standard_socket(
            &fs::symlink_metadata(file)?,
            Some(meta.gid())
        ));
        Ok(())
    }

    #[test]
    fn verifies_the_actual_supplementary_groups() -> Result<()> {
        assert!(groups_include("Uid:\t999 999\nGroups:\t987 988\n", 988)?);
        assert!(!groups_include("Groups:\t987 1988\n", 988)?);
        assert!(groups_include("Gid:\t988 988\n", 988).is_err());
        Ok(())
    }
}
