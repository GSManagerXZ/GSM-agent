use super::{
    Binary, PUBLIC_KEY_ENV, SIGNING_KEY_ENV, digest, executable, public_hex, snapshot_binary,
};
use anyhow::{Context, Result, ensure};
use gsm_release_package::{ReleasePublicKey, release_key_id};
use serde::Deserialize;
use std::{
    env,
    path::{Path, PathBuf},
    process::Command,
};

pub fn panel_root(agent: &Path) -> Result<PathBuf> {
    let path = agent
        .parent()
        .context("Agent 源码没有父目录")?
        .join("GSM-panel");
    ensure!(
        path.join("go.mod").is_file(),
        "未找到 Panel 源码：{}",
        path.display()
    );
    Ok(path)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Info {
    pub version: String,
    pub schema: u32,
    pub plugin_signing_protocol: Option<u32>,
    pub plugin_signing_key_id: Option<String>,
    pub standard_deployment_protocol: Option<u32>,
}

pub struct PanelBuild {
    pub binary: Binary,
    pub schema: u32,
}

fn go_build(root: &Path, goarch: &str, public: &ReleasePublicKey) -> Command {
    let mut command = Command::new("go");
    let hex = public_hex(public);
    command
        .current_dir(root)
        .env_remove(SIGNING_KEY_ENV)
        .env(PUBLIC_KEY_ENV, &hex)
        .env("CGO_ENABLED", "0")
        .env("GOOS", env::consts::OS)
        .env("GOARCH", goarch)
        .args(["build", "-mod=readonly", "-trimpath", "-ldflags"])
        .arg(format!(
            "-X github.com/GSManagerXZ/GSM-panel/internal/systemupgrade.ReleasePublicKeyHex={hex}"
        ));
    command
}

// 调用方持有工作区构建锁，前端打包和 Go 嵌入必须读取同一次产物。
pub fn build_panel(root: &Path, home: &Path, public: &ReleasePublicKey) -> Result<PanelBuild> {
    let web = root.join("web");
    for args in [&["ci"][..], &["run", "build"][..]] {
        let mut npm = if cfg!(windows) {
            let mut command = Command::new("cmd.exe");
            command.args(["/d", "/c", "npm.cmd"]);
            command
        } else {
            Command::new("npm")
        };
        let status = npm
            .current_dir(&web)
            .env_remove(super::SIGNING_KEY_ENV)
            .args(args)
            .status()
            .context("无法执行面板前端构建，请检查 Node.js 和 npm")?;
        ensure!(
            status.success(),
            "npm {} 失败（{status}）；未发布面板",
            args.join(" ")
        );
    }
    let temp = tempfile::tempdir_in(home)?;
    let name = executable("gsm-panel");
    let source = temp.path().join(&name);
    let goarch = match env::consts::ARCH {
        "x86_64" => "amd64",
        arch => anyhow::bail!("面板未发布 {arch} 构建"),
    };
    let status = go_build(root, goarch, public)
        .arg("-o")
        .arg(&source)
        .arg(".")
        .status()
        .context("无法执行 Go 面板构建")?;
    ensure!(status.success(), "面板 Go 构建失败（{status}）");
    let info = Command::new(&source)
        .env_remove(super::SIGNING_KEY_ENV)
        .arg("release-info")
        .output()?;
    ensure!(
        info.status.success(),
        "面板静态检查失败：{}",
        String::from_utf8_lossy(&info.stderr)
    );
    let info: Info = serde_json::from_slice(&info.stdout).context("无效的面板构建元数据")?;
    ensure!(
        !info.version.is_empty() && info.schema > 0,
        "面板构建版本或数据库版本不合法"
    );
    let key_id = release_key_id(public);
    ensure!(
        info.plugin_signing_protocol == Some(1)
            && info.plugin_signing_key_id.as_deref() == Some(key_id.as_str()),
        "面板构建未报告同一所有者的强制签名策略"
    );
    ensure!(
        info.standard_deployment_protocol
            == Some(gsm_release_package::policy::STANDARD_DEPLOYMENT_PROTOCOL),
        "面板构建未报告兼容的标准部署协议，未发布组合包"
    );
    let sha256 = digest(&source)?;
    let path = snapshot_binary(&home.join("panels").join(key_id), &source, &name, &sha256)?;
    Ok(PanelBuild {
        binary: Binary {
            path,
            version: info.version,
            sha256,
        },
        schema: info.schema,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn public_key_changes_go_linker_input() {
        for key in [[1; 32], [2; 32]] {
            let hex = public_hex(&key);
            let command = go_build(Path::new("."), "amd64", &key);
            assert!(command.get_args().any(|arg| {
                arg.to_string_lossy()
                    .ends_with(&format!("ReleasePublicKeyHex={hex}"))
            }));
            assert!(
                command
                    .get_envs()
                    .any(|(name, value)| name == SIGNING_KEY_ENV && value.is_none())
            );
        }
    }
}
