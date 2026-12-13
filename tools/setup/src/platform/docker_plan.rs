//! 仅供本机安装菜单使用。脚本在参数内部还会调用 eval、sed 和 Shell 分词，
//! 因此这里只接受可无损传递的 HTTPS 主机、端口及 CE 仓库子路径。
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};

pub const URL: &str = "https://raw.githubusercontent.com/SuperManito/LinuxMirrors/e98843111b6ceddc36a809b4a5d7737f7d59c6c2/DockerInstallation.sh";
pub const SHA: &str = "21a38215a3fbc0a2236bac837ddbe96a8cb3059310761c0ec8fe961b02425881";

fn source(input: &str, ce: bool) -> Result<String> {
    let s = input
        .strip_prefix("https://")
        .unwrap_or(input)
        .trim_end_matches('/');
    let mut parts = s.split('/');
    let host = parts.next().unwrap_or_default();
    let valid = |p: &str| {
        !p.is_empty()
            && p != "."
            && p != ".."
            && p.bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"-._".contains(&c))
    };
    let authority = host
        .parse::<http::uri::Authority>()
        .context("源地址不是有效域名或主机端口")?;
    ensure!(
        s.len() <= 512
            && valid(authority.host())
            && !host.contains('@')
            && !host.starts_with('-')
            && (!host.contains(':') || authority.port_u16().is_some_and(|p| p != 0))
            && (ce || !s.contains('/'))
            && parts.all(valid),
        "仅支持 HTTPS 主机和可选端口；仅 CE 源可带普通子路径，不能包含凭据、查询、逗号或命令字符"
    );
    Ok(s.to_string())
}

pub struct Plan {
    pub args: Vec<String>,
    pub mirrors: Vec<String>,
    pub config: Value,
    pub install: bool,
}
impl Plan {
    pub fn new(ce: Option<&str>, mirror: &str, mut config: Value) -> Result<Self> {
        let obj = config
            .as_object_mut()
            .context("daemon.json 必须是 JSON 对象，不接管")?;
        let mut mirrors = Vec::new();
        if let Some(existing) = obj.get("registry-mirrors") {
            for value in existing
                .as_array()
                .context("现有 registry-mirrors 不是数组，不接管")?
            {
                let url = value.as_str().context("现有镜像源不是字符串，不接管")?;
                ensure!(
                    url.starts_with("https://"),
                    "现有源无法用 LinuxMirrors HTTPS 参数原样表示，不接管"
                );
                let domain = source(url, false)?;
                if !mirrors
                    .iter()
                    .any(|s: &String| s.eq_ignore_ascii_case(&domain))
                {
                    mirrors.push(domain)
                }
            }
        }
        let domain = source(mirror, false)?;
        ensure!(
            domain != "registry.hub.docker.com",
            "Docker Hub 官方地址表示删除镜像加速器，请填写加速器域名"
        );
        if !mirrors.iter().any(|s| s.eq_ignore_ascii_case(&domain)) {
            mirrors.push(domain)
        }
        let mut args = vec![
            "--lang".into(),
            "zh-hans".into(),
            "--clean-screen".into(),
            "false".into(),
            "--ignore-backup-tips".into(),
        ];
        if let Some(s) = ce {
            args.extend(["--source".into(), source(s, true)?]);
            args.extend(
                [
                    "--protocol",
                    "https",
                    "--use-intranet-source",
                    "false",
                    "--install-latest",
                    "true",
                    "--close-firewall",
                    "false",
                ]
                .map(str::to_string),
            );
        } else {
            args.push("--only-registry".into())
        }
        args.extend(["--source-registry".into(), mirrors.join(",")]);
        let mirrors = mirrors
            .into_iter()
            .map(|s| format!("https://{s}"))
            .collect::<Vec<_>>();
        obj.insert("registry-mirrors".into(), json!(mirrors));
        Ok(Self {
            args,
            mirrors,
            config,
            install: ce.is_some(),
        })
    }
}

// 只处理锁定的 MIT 脚本。首装不卸载/自动清理其它包，不删除软件源或旧密钥；
// 把 daemon.json 写到隔离目录，由安装器核对后提交并接管重启、失败回退。
pub fn reviewed(bytes: &[u8]) -> Result<String> {
    use sha2::{Digest, Sha256};
    ensure!(
        format!("{:x}", Sha256::digest(bytes)) == SHA,
        "LinuxMirrors 脚本摘要不符，未执行；请核实发行版本"
    );
    let mut s = std::str::from_utf8(bytes)?.to_owned();
    for (from, to, count) in [
        ("Dir_Docker=/etc/docker\n", "Dir_Docker=$PWD/staged\n", 1),
        ("        close_firewall_service\n", "        :\n", 1),
        ("        uninstall_original_version\n", "        :\n", 2),
        (
            "        sed -i '/docker-ce/d' $File_AptSourceList\n",
            "        :\n",
            1,
        ),
        ("        rm -rf $File_DockerSourceList\n", "        :\n", 1),
        (
            "        rm -rf $Dir_YumRepos/*docker*.repo\n",
            "        :\n",
            1,
        ),
        (
            "        apt-key del 9DC8 5822 9FC7 DD38 854A E2D8 8D81 803C 0EBF CD88 >/dev/null 2>&1 # 删除旧的密钥\n",
            "        :\n",
            1,
        ),
        (
            "        [ -f \"${file_keyring}\" ] && rm -rf $file_keyring\n",
            "        :\n",
            1,
        ),
        ("    systemctl daemon-reload\n", "    :\n", 1),
        ("        systemctl restart docker\n", "        :\n", 1),
        ("        check_installed_result\n", "        :\n", 1),
    ] {
        ensure!(
            s.matches(from).count() == count,
            "已审阅脚本的保护点不匹配，未执行"
        );
        s = s.replace(from, to);
    }
    Ok(s)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    #[ignore = "需要提供锁定提交的离线脚本样本，不执行脚本"]
    fn pinned_source() -> Result<()> {
        let s = reviewed(&std::fs::read(
            std::env::var_os("GSM_LINUXMIRRORS_FIXTURE").context("缺少脚本样本")?,
        )?)?;
        assert!(!s.contains("        uninstall_original_version\n"));
        assert!(s.contains("Dir_Docker=$PWD/staged"));
        assert!(!s.contains("        systemctl restart docker\n"));
        Ok(())
    }
    #[test]
    fn preserves_mirrors_and_daemon_settings() -> Result<()> {
        let old = json!({"registry-mirrors":["https://old.example/","https://old.example"],"data-root":"/disk/docker","log-opts":{"max-file":"4"}});
        let plan = Plan::new(None, "new.example:443", old.clone())?;
        assert!(!plan.install);
        assert_eq!(
            plan.mirrors,
            ["https://old.example", "https://new.example:443"]
        );
        assert!(plan.args.contains(&"--only-registry".into()));
        assert!(!plan.args.contains(&"--install-latest".into()));
        assert_eq!(plan.config["data-root"], old["data-root"]);
        assert_eq!(plan.config["log-opts"], old["log-opts"]);
        assert_eq!(
            Plan::new(None, "new.example:443", plan.config.clone())?.config,
            plan.config
        );
        Ok(())
    }
    #[test]
    fn install_is_noninteractive_and_preserves_firewall() {
        let p = Plan::new(
            Some("https://ce.example/docker-ce"),
            "mirror.example",
            json!({}),
        )
        .unwrap();
        for pair in [
            ["--protocol", "https"],
            ["--source", "ce.example/docker-ce"],
            ["--install-latest", "true"],
            ["--source-registry", "mirror.example"],
            ["--use-intranet-source", "false"],
            ["--close-firewall", "false"],
        ] {
            assert!(p.args.windows(2).any(|w| w == pair))
        }
        assert!(p.args.contains(&"--ignore-backup-tips".into()));
        assert!(!p.args.contains(&"--only-registry".into()));
        for bad in [
            "bad;echo",
            "user@host",
            "bad,host",
            "http://host",
            "example/$(x)",
            "abc:443;foo",
        ] {
            assert!(
                Plan::new(Some(bad), "mirror.example", json!({})).is_err(),
                "{bad}"
            );
        }
        assert!(reviewed(b"wrong").is_err());
        assert!(URL.starts_with("https://"));
    }
}
