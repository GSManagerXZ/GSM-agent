use anyhow::{Context, Result, bail, ensure};
use gsm_network_sdk::{NetworkClient, RequestOptions};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

pub const STAR: &str = "https://download.xiaozhuhouses.asia";
pub const UA: &str = "GSManager4/java-runtime";
const OS: &str = std::env::consts::OS;
const WIN: bool = cfg!(windows);
// 含 Minecraft 1.17 / Forge 1.17 与 Paper 1.16.5 所需的 Java 16；星辰没有 16 的固定资产，由其他发行方提供。
const PRESETS: [u16; 8] = [8, 11, 16, 17, 21, 25, 27, 28];
#[derive(Deserialize, Serialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct Target {
    pub provider: String,
    pub channel: String,
    #[serde(deserialize_with = "integer")]
    pub major: u16,
}
fn integer<'de, D: serde::Deserializer<'de>>(d: D) -> Result<u16, D::Error> {
    let n = f64::deserialize(d)?;
    if n.fract() != 0.0 || !(1.0..=65535.0).contains(&n) {
        return Err(serde::de::Error::custom("主版本必须是正整数"));
    }
    Ok(n as u16)
}
impl Target {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            matches!(self.channel.as_str(), "ga" | "ea"),
            "仅支持 ga 或 ea 通道"
        );
        match self.provider.as_str() {
            "sponsor" => ensure!(
                self.channel == "ga" && star(self.major, WIN).is_some(),
                "星辰没有本平台对应的 GA JDK"
            ),
            "adoptium" | "azul" => (),
            _ => bail!("不支持的 JDK 发行源，请刷新目录"),
        }
        Ok(())
    }
}

fn star(major: u16, win: bool) -> Option<&'static str> {
    Some(match (major, win) {
        (8, false) => "eba19d9b0eb2f5ee0af4aa1410e7e8ea/openjdk-8u44-linux-x64.tar.gz",
        (11, true) => "09844c5699181cace0c50838a01b3afa/openjdk-11.0.0.2_windows-x64.zip",
        (17, true) => "7dc046a7855530363fac794781bdf767/openjdk-17.0.0.1+2_windows-x64_bin.zip",
        (17, false) => "25b171ae761d3222bd0f91ddca373d32/openjdk-17.0.0.1+2_linux-x64_bin.tar.gz",
        (21, true) => "a436ba580cf68550b0a14408105eb8d5/openjdk-21+35_windows-x64_bin.zip",
        (21, false) => "521a8c9551a8cd0923825789e3be5054/openjdk-21+35_linux-x64_bin.tar.gz",
        (25, true) => "1e1b2424fef706eb9f13851ad9081aff/openjdk-25+36_windows-x64_bin.zip",
        (25, false) => "59e59a84f693481bb7a29802a2ef5253/openjdk-25+36_linux-x64_bin.tar.gz",
        (27, true) => "b1b2ce98fd714e8202a6d0cd8893237e/openjdk-27+35_windows-x64_bin.zip",
        (27, false) => "57849c8d615de1b355d88ba2fa2d6bf2/openjdk-27+35_linux-x64_bin.tar.gz",
        _ => return None,
    })
}
pub fn image_catalog(target: Option<Target>) -> Value {
    match target {
        Some(target) => json!({"target":target,"available":false,"archive":null}),
        None => {
            json!({"os":OS,"arch":std::env::consts::ARCH,"imageManaged":true,"providers":[],"presets":[]})
        }
    }
}

pub fn presets() -> Value {
    let star_versions: Vec<_> = PRESETS
        .into_iter()
        .filter(|m| star(*m, WIN).is_some())
        .collect();
    json!({"os":OS,"arch":std::env::consts::ARCH,"presets":PRESETS,"providers":[
        {"id":"sponsor","label":"星辰全球下载源","majors":star_versions,"channels":["ga"]},
        {"id":"adoptium","label":"Eclipse Temurin","majors":PRESETS,"custom":true,"channels":["ga","ea"]},
        {"id":"azul","label":"Azul Zulu","majors":PRESETS,"custom":true,"channels":["ga","ea"]}]})
}

pub struct Asset {
    pub url: String,
    pub sha: Option<[u8; 32]>,
}
async fn get(net: &NetworkClient, url: String) -> Result<Value> {
    let r = net
        .request(RequestOptions::new(url, UA), "GET", None)
        .await
        .map_err(|_| anyhow::anyhow!("查询 JDK 元数据失败，请检查 network.egress 和网络后重试"))?;
    if r.head.status == 404 {
        return Ok(json!([]));
    }
    ensure!(
        r.head.status == 200,
        "JDK 元数据服务返回 HTTP {}，请稍后重试",
        r.head.status
    );
    serde_json::from_slice(&r.body).context("JDK 元数据格式不正确，请稍后重试")
}
fn checked(url: &str, checksum: &Value, prefix: &str) -> Result<Asset> {
    ensure!(
        url.starts_with(prefix) && url.ends_with(if WIN { ".zip" } else { ".tar.gz" }),
        "JDK 资产来源或包类型不符，请刷新目录"
    );
    let mut sha = [0; 32];
    hex::decode_to_slice(checksum.as_str().unwrap_or_default(), &mut sha)
        .context("JDK 上游摘要缺失或格式错误")?;
    Ok(Asset {
        url: url.into(),
        sha: Some(sha),
    })
}
pub async fn resolve(net: &NetworkClient, target: &Target) -> Result<Option<Asset>> {
    target.validate()?;
    let major = target.major;
    let channel = &target.channel;
    match target.provider.as_str() {
        "sponsor" => Ok(star(major, WIN).map(|s| Asset {
            url: format!("{STAR}/d/{s}"),
            sha: None,
        })),
        "adoptium" => {
            let data=get(net,format!("https://api.adoptium.net/v3/assets/feature_releases/{major}/{channel}?architecture=x64&image_type=jdk&os={OS}&jvm_impl=hotspot&vendor=eclipse&page_size=1")).await?;
            let Some(release) = data.as_array().context("Temurin 目录格式错误")?.first()
            else {
                return Ok(None);
            };
            ensure!(
                release["version_data"]["major"] == major && release["release_type"] == *channel,
                "Temurin 版本或通道不匹配"
            );
            let Some(b) = release["binaries"]
                .as_array()
                .context("Temurin 缺少资产列表")?
                .iter()
                .find(|b| b["architecture"] == "x64" && b["os"] == OS && b["image_type"] == "jdk")
            else {
                return Ok(None);
            };
            let p = &b["package"];
            checked(
                p["link"].as_str().unwrap_or_default(),
                &p["checksum"],
                "https://github.com/adoptium/",
            )
            .map(Some)
        }
        _ => {
            let format = if WIN { "zip" } else { "tar.gz" };
            let base = "https://api.azul.com/metadata/v1/zulu/packages/";
            let data=get(net,format!("{base}?java_version={major}&os={OS}&arch=x86_64&archive_type={format}&java_package_type=jdk&javafx_bundled=false&release_status={channel}&latest=true")).await?;
            let suffix = if WIN {
                "-win_x64.zip"
            } else {
                "-linux_x64.tar.gz"
            };
            let Some(p) = data
                .as_array()
                .context("Zulu 目录格式错误")?
                .iter()
                .find(|p| {
                    p["java_version"][0] == major
                        && p["name"].as_str().is_some_and(|s| {
                            s.contains("-jdk") && s.ends_with(suffix) && !s.contains("-crac-")
                        })
                })
            else {
                return Ok(None);
            };
            let id = Uuid::parse_str(p["package_uuid"].as_str().unwrap_or_default())
                .context("Zulu 资产编号无效")?;
            let info = get(net, format!("{base}{id}")).await?;
            ensure!(
                info["arch"] == "x86"
                    && info["hw_bitness"] == 64
                    && info["os"] == OS
                    && info["java_package_type"] == "jdk"
                    && info["release_status"] == *channel
                    && info["download_url"] == p["download_url"]
                    && info["java_version"][0] == major,
                "Zulu 资产详情与目录不一致"
            );
            checked(
                info["download_url"].as_str().unwrap_or_default(),
                &info["sha256_hash"],
                "https://cdn.azul.com/zulu/bin/",
            )
            .map(Some)
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn image_catalog_never_offers_downloads() {
        assert_eq!(
            image_catalog(None),
            json!({"os":OS,"arch":std::env::consts::ARCH,"imageManaged":true,"providers":[],"presets":[]})
        );
        let input = json!({"provider":"adoptium","channel":"ga","major":21});
        let target = serde_json::from_value(input.clone()).unwrap();
        assert_eq!(
            image_catalog(Some(target)),
            json!({"target":input,"available":false,"archive":null})
        );
        assert!(presets().get("imageManaged").is_none());
    }

    #[test]
    fn platform_and_input() {
        assert!(star(8, true).is_none());
        assert!(star(8, false).is_some());
        // 星辰 Linux Java 11 的旧下载入口已返回 HTTP 410，不能再作为可选资产。
        assert!(star(11, false).is_none());
        assert!(star(11, true).is_some());
        assert!(star(16, true).is_none());
        assert!(star(16, false).is_none());
        assert!(
            presets()["presets"]
                .as_array()
                .is_some_and(|items| items.contains(&json!(16)))
        );
        let sponsors = presets()["providers"]
            .as_array()
            .and_then(|providers| providers.first())
            .and_then(|provider| provider["majors"].as_array())
            .cloned()
            .unwrap_or_default();
        assert!(!sponsors.contains(&json!(16)));
        for provider in &presets()["providers"].as_array().unwrap()[1..] {
            assert!(
                provider["majors"]
                    .as_array()
                    .is_some_and(|items| items.contains(&json!(16)))
            );
            assert_eq!(provider["custom"], true);
            assert!(
                provider["majors"]
                    .as_array()
                    .is_some_and(|items| items.contains(&json!(11)))
            );
        }
        assert!(star(28, false).is_none());
        let mut input = json!({"provider":"sponsor","channel":"ga","major":21.0});
        assert!(
            serde_json::from_value::<Target>(input.clone())
                .unwrap()
                .validate()
                .is_ok()
        );
        input["url"] = json!("https://example.org");
        assert!(serde_json::from_value::<Target>(input).is_err());
    }
}
