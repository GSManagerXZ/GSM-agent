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
