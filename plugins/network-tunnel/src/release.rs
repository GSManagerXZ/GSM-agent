use anyhow::{Context, Result, ensure};
use gsm_network_sdk::{NetworkClient, RequestOptions};
use gsm_plugin_sdk::TaskContext;
use semver::Version;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

#[derive(Deserialize)]
struct Metadata {
    id: u64,
    tag_name: String,
    draft: bool,
    prerelease: bool,
    assets: Vec<Asset>,
}
#[derive(Deserialize)]
struct Asset {
    id: u64,
    name: String,
    state: String,
    browser_download_url: String,
    digest: Option<String>,
    size: u64,
}
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Release {
    pub tag: String,
    pub version: String,
    pub release_id: String,
    pub asset_id: String,
    pub asset: String,
    pub archive_sha256: String,
    pub size: u64,
}
impl Release {
    pub fn url(&self) -> String {
        format!(
            "https://github.com/fatedier/frp/releases/download/{}/{}",
            self.tag, self.asset
        )
    }
    fn parse(bytes: &[u8]) -> Result<Self> {
        let m: Metadata = serde_json::from_slice(bytes).context("官方发行元数据格式有误")?;
        let version = Version::parse(
            m.tag_name
                .strip_prefix('v')
                .context("发行标签缺少版本前缀")?,
        )
        .context("无法识别官方版本号")?;
        ensure!(
            !m.draft && !m.prerelease && version.pre.is_empty() && version.build.is_empty(),
            "官方返回的不是正式版本，请稍后重新查新"
        );
        let platform = if cfg!(windows) {
            "windows_amd64.zip"
        } else {
            "linux_amd64.tar.gz"
        };
        let name = format!("frp_{version}_{platform}");
        let mut assets = m.assets.into_iter().filter(|a| a.name == name);
        let a = assets.next().context("该发行缺少本平台的 frpc 归档")?;
        ensure!(
            assets.next().is_none()
                && a.state == "uploaded"
                && (1..=crate::install::LIMIT as u64).contains(&a.size),
            "平台归档重复、未就绪或超过下载限制"
        );
        let digest = a
            .digest
            .as_deref()
            .and_then(|s| s.strip_prefix("sha256:"))
            .filter(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()))
            .context("官方资产缺少可信 SHA-256，不会执行")?;
        let release = Self {
            tag: m.tag_name,
            version: version.to_string(),
            release_id: m.id.to_string(),
            asset_id: a.id.to_string(),
            asset: name,
            archive_sha256: digest.to_ascii_lowercase(),
            size: a.size,
        };
        ensure!(
            a.browser_download_url == release.url(),
            "发行资产地址与官方版本不匹配"
        );
        Ok(release)
    }
    pub async fn latest(ctx: &TaskContext) -> Result<Self> {
        // publicHttps 是下载专用模式；普通 GET 不跟随跳转，固定访问官方 API。
        let opts = RequestOptions::new(
            "https://api.github.com/repos/fatedier/frp/releases/latest",
            "GSManager/network.tunnel",
        );
        let response = NetworkClient::new(ctx)
            .request(opts, "GET", None)
            .await
            .context("获取 FRP 官方稳定版失败，请检查出站联网插件")?;
        ensure!(
            response.head.status == 200,
            "官方发行查询返回 HTTP {}，请核对网络或 API 配额后重试",
            response.head.status
        );
        Self::parse(&response.body)
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Candidate {
    pub release: Release,
    pub candidate_id: String,
    pub checked_at: String,
    pub current_version: String,
    pub update_available: bool,
}
impl Candidate {
    pub fn new(release: Release, baseline: &str, instance: &str) -> Result<Self> {
        let update_available =
            !baseline.is_empty() && Version::parse(&release.version)? > Version::parse(baseline)?;
        let candidate_id = hex::encode(Sha256::digest(serde_json::to_vec(&(
            &release, baseline, instance,
        ))?));
        Ok(Self {
            release,
            candidate_id,
            checked_at: chrono::Utc::now().to_rfc3339(),
            current_version: baseline.into(),
            update_available,
        })
    }
    pub fn confirm(&self, id: &str, expected: &str, current: &Self) -> Result<()> {
        ensure!(
            self.current_version == expected && current.current_version == expected,
            "已安装版本发生变化，请重新检查更新"
        );
        ensure!(
            self.candidate_id == id && current.candidate_id == id,
            "候选已失效或官方资产发生变化，请重新查新并确认"
        );
        ensure!(current.update_available, "没有可用的更高稳定版本");
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};
    fn metadata() -> Value {
        let suffix = if cfg!(windows) {
            "windows_amd64.zip"
        } else {
            "linux_amd64.tar.gz"
        };
        let name = format!("frp_1.23.4_{suffix}");
        json!({"id":123,"tag_name":"v1.23.4","draft":false,"prerelease":false,"assets":[{"id":456,"size":500,"name":name,"state":"uploaded","digest":format!("sha256:{}","ab".repeat(32)),"browser_download_url":format!("https://github.com/fatedier/frp/releases/download/v1.23.4/{name}")}]})
    }
    fn parse(v: &Value) -> Result<Release> {
        Release::parse(&serde_json::to_vec(v)?)
    }
    #[test]
    fn stable_exact_asset_and_digest_only() -> Result<()> {
        assert_eq!(parse(&metadata())?.version, "1.23.4");
        for key in ["draft", "prerelease"] {
            let mut data = metadata();
            data[key] = json!(true);
            assert!(parse(&data).is_err());
        }
        for (key, value) in [
            ("name", json!("other")),
            ("digest", Value::Null),
            ("digest", json!("sha256:00")),
            ("browser_download_url", json!("https://other.invalid/frp")),
        ] {
            let mut data = metadata();
            data["assets"][0][key] = value;
            assert!(parse(&data).is_err());
        }
        let mut data = metadata();
        data["tag_name"] = json!("v1.23.4-beta.1");
        assert!(parse(&data).is_err());
        Ok(())
    }
    #[test]
    fn candidate_binds_asset_version_and_install_instance() -> Result<()> {
        let release = parse(&metadata())?;
        let c = Candidate::new(release.clone(), "1.9.0", "first")?;
        c.confirm(&c.candidate_id, "1.9.0", &c)?;
        assert!(!Candidate::new(release.clone(), "1.23.4", "first")?.update_available);
        assert!(
            c.confirm(
                &c.candidate_id,
                "1.9.0",
                &Candidate::new(release.clone(), "1.9.0", "second")?
            )
            .is_err()
        );
        let mut replaced = release;
        replaced.asset_id = "different".into();
        assert!(
            c.confirm(
                &c.candidate_id,
                "1.9.0",
                &Candidate::new(replaced, "1.9.0", "first")?
            )
            .is_err()
        );
        assert!(c.confirm(&c.candidate_id, "1.8.0", &c).is_err());
        Ok(())
    }
}
