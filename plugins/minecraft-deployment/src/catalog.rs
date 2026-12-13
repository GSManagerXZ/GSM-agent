use crate::{
    config::Config,
    mirror::{self, Mirror},
    model::{CatalogQuery, Core, error, invalid},
    net,
    state::Store,
};
use gsm_network_sdk::NetworkClient;
use gsm_plugin_sdk::{CallCode, CallError};
use serde::Serialize;
use serde_json::{Map, Value, json};
use std::time::Duration;

const MOJANG_MANIFEST: &str = "https://launchermeta.mojang.com/mc/game/version_manifest_v2.json";
const PAPER_API: &str = "https://api.papermc.io/v2/projects/paper";
const FABRIC_META: &str = "https://meta.fabricmc.net/v2";
const FABRIC_MAVEN: &str = "https://maven.fabricmc.net/net/fabricmc/fabric-installer";
const FORGE_PROMOTIONS: &str =
    "https://files.minecraftforge.net/net/minecraftforge/forge/promotions_slim.json";
const FORGE_MAVEN: &str = "https://maven.minecraftforge.net/net/minecraftforge/forge";

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ServerFile {
    pub(crate) url: String,
    pub(crate) sha1: String,
    pub(crate) size: u64,
}

pub(crate) struct VanillaVersion {
    pub(crate) server: ServerFile,
    pub(crate) java_major: u32,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PaperArtifact {
    pub(crate) build: u32,
    pub(crate) file: String,
    pub(crate) url: String,
    pub(crate) sha256: String,
    pub(crate) size: u64,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct FabricPlan {
    pub(crate) loader: String,
    pub(crate) installer_version: String,
    pub(crate) installer_url: String,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ForgePlan {
    pub(crate) version: String,
    pub(crate) tag: String,
    pub(crate) installer_url: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) installer_sha1: Option<String>,
}

pub(crate) struct CatalogList {
    pub(crate) versions: Vec<String>,
    pub(crate) source: &'static str,
    pub(crate) note: Option<String>,
}

pub(crate) struct Catalog<'a> {
    client: &'a NetworkClient,
    store: &'a Store,
    ttl: Duration,
    mirror: Mirror<'a>,
}

impl<'a> Catalog<'a> {
    pub(crate) fn new(client: &'a NetworkClient, store: &'a Store, config: &Config) -> Self {
        let ttl = Duration::from_secs(config.catalog_cache_seconds());
        Self {
            client,
            store,
            ttl,
            mirror: Mirror::new(client, store, ttl),
        }
    }

    pub(crate) fn mirror(&self) -> &Mirror<'a> {
        &self.mirror
    }

    pub(crate) async fn describe(&self, query: &CatalogQuery) -> Result<Value, CallError> {
        let mut output = Map::new();
        output.insert("core".into(), json!(query.core));
        output.insert("attribution".into(), json!(mirror::ATTRIBUTION));
        output.insert("home".into(), json!(mirror::HOME));
        let list = self.versions(query.core).await?;
        output.insert("source".into(), json!(list.source));
        output.insert("versions".into(), json!(list.versions));
        if let Some(note) = list.note {
            output.insert("note".into(), json!(note));
        }
        if let Some(version) = &query.minecraft_version {
            output.insert("minecraftVersion".into(), json!(version));
            match query.core {
                Core::Vanilla => {
                    let detail = self.vanilla(version).await?;
                    output.insert("server".into(), json!(detail.server));
                    output.insert("javaMajor".into(), json!(detail.java_major));
                }
                Core::Paper => {
                    let artifact = self.paper_artifact(version, query.build.as_deref()).await?;
                    output.insert("artifact".into(), json!(artifact));
                }
                Core::Fabric => {
                    let plan = self.fabric_plan(version, query.build.as_deref()).await?;
                    output.insert("fabric".into(), json!(plan));
                    if let Ok(detail) = self.vanilla(version).await {
                        output.insert("javaMajor".into(), json!(detail.java_major));
                    }
                }
                Core::Forge => {
                    let plan = self.forge_plan(version, query.build.as_deref()).await?;
                    output.insert("forge".into(), json!(plan));
                    if let Ok(detail) = self.vanilla(version).await {
                        output.insert("javaMajor".into(), json!(detail.java_major));
                    }
                }
            }
        }
        Ok(Value::Object(output))
    }

    /// 清单优先走 MSL 镜像；镜像不可用时回退对应上游官方 API。
    pub(crate) async fn versions(&self, core: Core) -> Result<CatalogList, CallError> {
        match self.mirror.versions(server_name(core)).await {
            Ok(versions) => Ok(CatalogList {
                versions,
                source: "msl",
                note: None,
            }),
            Err(failure) => self.official_versions(core, failure).await,
        }
    }

    async fn official_versions(
        &self,
        core: Core,
        mirror_failure: CallError,
    ) -> Result<CatalogList, CallError> {
        let (url, key, stage) = match core {
            Core::Vanilla | Core::Fabric => {
                (MOJANG_MANIFEST, "mojang.manifest", "Mojang 版本清单获取")
            }
            Core::Paper => (PAPER_API, "paper.versions", "PaperMC 版本清单获取"),
            Core::Forge => (FORGE_PROMOTIONS, "forge.promotions", "Forge 版本清单获取"),
        };
        let body = self
            .json(url, key, stage)
            .await
            .map_err(|official| both_failed(&mirror_failure, &official))?;
        let (versions, source) = match core {
            Core::Vanilla | Core::Fabric => (vanilla_release_ids(&body)?, "mojang"),
            Core::Paper => (paper_version_ids(&body)?, "papermc"),
            Core::Forge => (forge_minecraft_versions(&body), "forge"),
        };
        Ok(CatalogList {
            versions,
            source,
            note: Some(format!(
                "MSL 镜像不可用（{}），已回退到官方清单",
                mirror_failure.message
            )),
        })
    }

    pub(crate) async fn vanilla(&self, version: &str) -> Result<VanillaVersion, CallError> {
        let manifest = self
            .json(MOJANG_MANIFEST, "mojang.manifest", "Mojang 版本清单获取")
            .await?;
        let url = manifest
            .get("versions")
            .and_then(Value::as_array)
            .and_then(|items| {
                items
                    .iter()
                    .find(|item| item.get("id").and_then(Value::as_str) == Some(version))
            })
            .and_then(|item| item.get("url"))
            .and_then(Value::as_str)
            .ok_or_else(|| {
                error(
                    CallCode::NotFound,
                    format!("Mojang 元数据没有 Minecraft 版本 {version}"),
                )
            })?
            .to_owned();
        let detail = self
            .json(
                &url,
                &format!("mojang.version.{version}"),
                "Mojang 版本详情获取",
            )
            .await?;
        parse_version_detail(&detail)
    }

    pub(crate) async fn paper_artifact(
        &self,
        version: &str,
        build: Option<&str>,
    ) -> Result<PaperArtifact, CallError> {
        let builds = self
            .json(
                &format!("{PAPER_API}/versions/{version}"),
                &format!("paper.builds.{version}"),
                "Paper 构建列表获取",
            )
            .await?;
        let ids = paper_build_ids(&builds)?;
        let selected = match build {
            Some(text) => {
                let parsed: u32 = text
                    .parse()
                    .map_err(|_| invalid("Paper 构建号必须是十进制数字"))?;
                if !ids.contains(&parsed) {
                    return Err(error(
                        CallCode::NotFound,
                        format!("Minecraft {version} 没有 Paper 构建 {parsed}"),
                    ));
                }
                parsed
            }
            None => *ids.last().expect("已确认非空的构建列表"),
        };
        let detail = self
            .json(
                &format!("{PAPER_API}/versions/{version}/builds/{selected}"),
                &format!("paper.build.{version}.{selected}"),
                "Paper 构建详情获取",
            )
            .await?;
        let (file, sha256, size) = paper_download(&detail)?;
        Ok(PaperArtifact {
            build: selected,
            url: format!("{PAPER_API}/versions/{version}/builds/{selected}/downloads/{file}"),
            file,
            sha256,
            size,
        })
    }

    pub(crate) async fn fabric_plan(
        &self,
        version: &str,
        loader: Option<&str>,
    ) -> Result<FabricPlan, CallError> {
        let loaders = self
            .json(
                &format!("{FABRIC_META}/versions/loader/{version}"),
                &format!("fabric.loaders.{version}"),
                "Fabric loader 清单获取",
            )
            .await?;
        let loader = fabric_loader(&loaders, loader)?;
        let installers = self
            .json(
                &format!("{FABRIC_META}/versions/installer"),
                "fabric.installers",
                "Fabric installer 清单获取",
            )
            .await?;
        let (installer_version, installer_url) = fabric_installer(&installers)?;
        Ok(FabricPlan {
            loader,
            installer_version,
            installer_url,
        })
    }

    pub(crate) async fn forge_plan(
        &self,
        version: &str,
        requested: Option<&str>,
    ) -> Result<ForgePlan, CallError> {
        let promotions = self
            .json(FORGE_PROMOTIONS, "forge.promotions", "Forge 版本清单获取")
            .await?;
        let forge = forge_version(&promotions, version, requested)?;
        let tag = format!("{version}-{forge}");
        let installer_url = format!("{FORGE_MAVEN}/{tag}/forge-{tag}-installer.jar");
        let installer_sha1 = match net::get_text(
            self.client,
            &format!("{installer_url}.sha1"),
            "Forge 安装器摘要获取",
        )
        .await
        {
            Ok(text) => dense_sha1(&text),
            Err(_) => None,
        };
        Ok(ForgePlan {
            version: forge,
            tag,
            installer_url,
            installer_sha1,
        })
    }

    async fn json(&self, url: &str, key: &str, stage: &str) -> Result<Value, CallError> {
        if let Some(body) = self.store.cached_json_ttl(key, self.ttl) {
            return Ok(body);
        }
        let value = net::get_json(self.client, url, stage).await?;
        let _ = self.store.put_cache(key, &value);
        Ok(value)
    }
}

fn server_name(core: Core) -> &'static str {
    match core {
        Core::Vanilla => "vanilla",
        Core::Paper => "paper",
        Core::Fabric => "fabric",
        Core::Forge => "forge",
    }
}

fn both_failed(mirror_failure: &CallError, official: &CallError) -> CallError {
    error(
        official.code,
        format!(
            "MSL 镜像与官方来源都不可用；镜像：{}；官方：{}",
            mirror_failure.message, official.message
        ),
    )
}

pub(crate) fn parse_version_detail(detail: &Value) -> Result<VanillaVersion, CallError> {
    let server = detail
        .pointer("/downloads/server")
        .ok_or_else(|| error(CallCode::Unavailable, "该 Minecraft 版本没有服务端下载"))?;
    let url = server
        .get("url")
        .and_then(Value::as_str)
        .ok_or_else(|| error(CallCode::Unavailable, "Mojang 服务端下载缺少地址"))?;
    let sha1 = server
        .get("sha1")
        .and_then(Value::as_str)
        .ok_or_else(|| error(CallCode::Unavailable, "Mojang 服务端下载缺少 SHA-1"))?;
    let size = server.get("size").and_then(Value::as_u64).unwrap_or(0);
    let java_major = detail
        .pointer("/javaVersion/majorVersion")
        .and_then(Value::as_u64)
        .and_then(|value| u32::try_from(value).ok())
        .ok_or_else(|| {
            error(
                CallCode::Unavailable,
                "Mojang 元数据缺少该版本要求的 Java 主版本",
            )
        })?;
    Ok(VanillaVersion {
        server: ServerFile {
            url: url.to_owned(),
            sha1: sha1.to_ascii_lowercase(),
            size,
        },
        java_major,
    })
}

fn vanilla_release_ids(manifest: &Value) -> Result<Vec<String>, CallError> {
    let versions = manifest
        .get("versions")
        .and_then(Value::as_array)
        .ok_or_else(|| error(CallCode::Unavailable, "Mojang 版本清单缺少 versions"))?;
    let ids: Vec<String> = versions
        .iter()
        .filter(|item| item.get("type").and_then(Value::as_str) == Some("release"))
        .filter_map(|item| item.get("id").and_then(Value::as_str))
        .map(str::to_owned)
        .collect();
    if ids.is_empty() {
        return Err(error(CallCode::Unavailable, "Mojang 版本清单没有正式版"));
    }
    Ok(ids)
}

fn paper_version_ids(body: &Value) -> Result<Vec<String>, CallError> {
    let versions = body
        .get("versions")
        .and_then(Value::as_array)
        .ok_or_else(|| error(CallCode::Unavailable, "PaperMC 版本清单缺少 versions"))?;
    let ids: Vec<String> = versions
        .iter()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect();
    if ids.is_empty() {
        return Err(error(CallCode::Unavailable, "PaperMC 版本清单为空"));
    }
    Ok(ids)
}

fn paper_build_ids(body: &Value) -> Result<Vec<u32>, CallError> {
    let builds = body
        .get("builds")
        .and_then(Value::as_array)
        .ok_or_else(|| error(CallCode::Unavailable, "Paper 构建列表缺少 builds"))?;
    let mut ids: Vec<u32> = builds
        .iter()
        .filter_map(Value::as_u64)
        .filter_map(|value| u32::try_from(value).ok())
        .collect();
    if ids.is_empty() {
        return Err(error(
            CallCode::NotFound,
            "该 Minecraft 版本没有可用的 Paper 构建",
        ));
    }
    ids.sort_unstable();
    Ok(ids)
}

fn paper_download(body: &Value) -> Result<(String, String, u64), CallError> {
    let application = body.pointer("/downloads/application").ok_or_else(|| {
        error(
            CallCode::Unavailable,
            "Paper 构建详情缺少 downloads.application",
        )
    })?;
    let name = application
        .get("name")
        .and_then(Value::as_str)
        .ok_or_else(|| error(CallCode::Unavailable, "Paper 构建详情缺少文件名"))?;
    if !name.ends_with(".jar") || name.contains(['/', '\\']) || name.len() > 128 {
        return Err(error(
            CallCode::Unavailable,
            "Paper 构建返回了不可用的文件名",
        ));
    }
    let sha256 = application
        .get("sha256")
        .and_then(Value::as_str)
        .map(|value| value.trim().to_ascii_lowercase())
        .filter(|value| value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit()))
        .ok_or_else(|| error(CallCode::Unavailable, "Paper 构建详情缺少 SHA-256"))?;
    let size = application.get("size").and_then(Value::as_u64).unwrap_or(0);
    Ok((name.to_owned(), sha256, size))
}

fn fabric_loader(body: &Value, requested: Option<&str>) -> Result<String, CallError> {
    let items = body
        .as_array()
        .ok_or_else(|| error(CallCode::Unavailable, "Fabric loader 清单不是数组"))?;
    let mut stable = None;
    let mut any = None;
    for item in items {
        let Some(version) = item.pointer("/loader/version").and_then(Value::as_str) else {
            continue;
        };
        if requested == Some(version) {
            return Ok(version.to_owned());
        }
        let is_stable = item
            .pointer("/loader/stable")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if any.is_none() {
            any = Some(version.to_owned());
        }
        if is_stable && stable.is_none() {
            stable = Some(version.to_owned());
        }
    }
    if let Some(requested) = requested {
        return Err(error(
            CallCode::NotFound,
            format!("Fabric Meta 没有该 Minecraft 版本的 loader {requested}"),
        ));
    }
    stable.or(any).ok_or_else(|| {
        error(
            CallCode::NotFound,
            "Fabric Meta 没有该 Minecraft 版本的 loader",
        )
    })
}

fn fabric_installer(body: &Value) -> Result<(String, String), CallError> {
    let items = body
        .as_array()
        .ok_or_else(|| error(CallCode::Unavailable, "Fabric installer 清单不是数组"))?;
    for item in items {
        if !item.get("stable").and_then(Value::as_bool).unwrap_or(false) {
            continue;
        }
        let Some(version) = item.get("version").and_then(Value::as_str) else {
            continue;
        };
        if version.is_empty()
            || version.len() > 32
            || !version.bytes().all(|byte| {
                byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'+' | b'-')
            })
        {
            continue;
        }
        if let Some(url) = item
            .get("url")
            .and_then(Value::as_str)
            .filter(|url| url.starts_with("https://"))
        {
            return Ok((version.to_owned(), url.to_owned()));
        }
        return Ok((
            version.to_owned(),
            format!("{FABRIC_MAVEN}/{version}/fabric-installer-{version}.jar"),
        ));
    }
    Err(error(
        CallCode::Unavailable,
        "Fabric Meta 没有可用的稳定 installer 版本",
    ))
}

fn forge_version(
    body: &Value,
    minecraft: &str,
    requested: Option<&str>,
) -> Result<String, CallError> {
    if let Some(requested) = requested {
        if !valid_forge_version(requested) {
            return Err(invalid("Forge 版本格式无效"));
        }
        return Ok(requested.to_owned());
    }
    let promos = body
        .get("promos")
        .and_then(Value::as_object)
        .ok_or_else(|| error(CallCode::Unavailable, "Forge 版本清单缺少 promos"))?;
    let read = |kind: &str| {
        promos
            .get(&format!("{minecraft}-{kind}"))
            .and_then(Value::as_str)
            .filter(|version| valid_forge_version(version))
            .map(str::to_owned)
    };
    read("recommended")
        .or_else(|| read("latest"))
        .ok_or_else(|| {
            error(
                CallCode::NotFound,
                format!("Forge 元数据没有 Minecraft {minecraft} 的推荐或最新版本"),
            )
        })
}

fn valid_forge_version(version: &str) -> bool {
    !version.is_empty()
        && version.len() <= 32
        && version
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'+' | b'-'))
}

fn forge_minecraft_versions(body: &Value) -> Vec<String> {
    let Some(promos) = body.get("promos").and_then(Value::as_object) else {
        return Vec::new();
    };
    let mut versions: Vec<String> = Vec::new();
    for key in promos.keys() {
        let minecraft = key.split('-').next().unwrap_or_default();
        if !minecraft.is_empty() && !versions.iter().any(|item| item == minecraft) {
            versions.push(minecraft.to_owned());
        }
    }
    versions.reverse();
    versions
}

fn dense_sha1(text: &str) -> Option<String> {
    let value = text
        .split_whitespace()
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    (value.len() == 40 && value.bytes().all(|byte| byte.is_ascii_hexdigit())).then_some(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vanilla_detail_requires_server_and_java_major() {
        let detail = json!({
            "id": "1.21.4",
            "javaVersion": {"majorVersion": 21, "component": "java-runtime-delta"},
            "downloads": {"server": {"url": "https://piston.example/server.jar", "sha1": "ABCD", "size": 5}}
        });
        let parsed =
            parse_version_detail(&detail).unwrap_or_else(|failure| panic!("{}", failure.message));
        assert_eq!(parsed.java_major, 21);
        assert_eq!(parsed.server.sha1, "abcd");
        assert_eq!(parsed.server.size, 5);
        assert!(parse_version_detail(&json!({"id": "x"})).is_err());
    }

    #[test]
    fn paper_builds_and_downloads_are_validated() {
        assert_eq!(
            paper_build_ids(&json!({"builds": [3, 1, 2]}))
                .unwrap_or_else(|failure| panic!("{}", failure.message)),
            vec![1, 2, 3]
        );
        assert!(paper_build_ids(&json!({"builds": []})).is_err());
        assert!(paper_build_ids(&json!({})).is_err());
        let detail = json!({"downloads": {"application": {"name": "paper-1.21.4-232.jar", "sha256": "a".repeat(64)}}});
        assert_eq!(
            paper_download(&detail)
                .unwrap_or_else(|failure| panic!("{}", failure.message))
                .0,
            "paper-1.21.4-232.jar"
        );
        let bad =
            json!({"downloads": {"application": {"name": "../x.jar", "sha256": "a".repeat(64)}}});
        assert!(paper_download(&bad).is_err());
    }

    #[test]
    fn fabric_and_forge_selection_follow_stability_rules() {
        let loaders = json!([
            {"loader": {"version": "0.16.10", "stable": false}},
            {"loader": {"version": "0.16.9", "stable": true}}
        ]);
        assert_eq!(
            fabric_loader(&loaders, None).unwrap_or_else(|failure| panic!("{}", failure.message)),
            "0.16.9"
        );
        assert_eq!(
            fabric_loader(&loaders, Some("0.16.10"))
                .unwrap_or_else(|failure| panic!("{}", failure.message)),
            "0.16.10"
        );
        assert!(fabric_loader(&loaders, Some("0.1.0")).is_err());
        let installers = json!([
            {"version": "1.0.2", "stable": false},
            {"version": "1.0.1", "stable": true}
        ]);
        let (version, url) =
            fabric_installer(&installers).unwrap_or_else(|failure| panic!("{}", failure.message));
        assert_eq!(version, "1.0.1");
        assert!(url.ends_with("fabric-installer-1.0.1.jar"));

        let promos = json!({"promos": {
            "1.21-latest": "51.0.33",
            "1.21-recommended": "51.0.30",
            "1.20.1-recommended": "47.2.0"
        }});
        assert_eq!(
            forge_version(&promos, "1.21", None)
                .unwrap_or_else(|failure| panic!("{}", failure.message)),
            "51.0.30"
        );
        assert_eq!(
            forge_version(&promos, "1.20.1", None)
                .unwrap_or_else(|failure| panic!("{}", failure.message)),
            "47.2.0"
        );
        assert_eq!(
            forge_version(&promos, "1.21", Some("51.0.33"))
                .unwrap_or_else(|failure| panic!("{}", failure.message)),
            "51.0.33"
        );
        assert!(forge_version(&promos, "1.22", None).is_err());
        assert!(forge_version(&promos, "1.21", Some("x; rm")).is_err());
        assert_eq!(forge_minecraft_versions(&promos), vec!["1.21", "1.20.1"]);
    }

    #[test]
    fn forge_latest_fallback_rejects_invalid_remote_versions() {
        let latest = json!({"promos": {"1.21-latest": "51.0.33"}});
        assert_eq!(
            forge_version(&latest, "1.21", None)
                .unwrap_or_else(|failure| panic!("{}", failure.message)),
            "51.0.33"
        );
        let invalid = json!({"promos": {"1.21-recommended": "../../escape"}});
        assert!(forge_version(&invalid, "1.21", None).is_err());
        let fallback = json!({"promos": {
            "1.21-recommended": "../../escape", "1.21-latest": "51.0.33"
        }});
        assert_eq!(
            forge_version(&fallback, "1.21", None)
                .unwrap_or_else(|failure| panic!("{}", failure.message)),
            "51.0.33"
        );
    }

    #[test]
    fn paper_versions_and_mojang_releases_filter_by_type() {
        let manifest = json!({"versions": [
            {"id": "26.1.1", "type": "release"},
            {"id": "26.2-snapshot", "type": "snapshot"}
        ]});
        assert_eq!(
            vanilla_release_ids(&manifest).unwrap_or_else(|failure| panic!("{}", failure.message)),
            vec!["26.1.1"]
        );
        assert!(vanilla_release_ids(&json!({"versions": []})).is_err());
        assert_eq!(
            paper_version_ids(&json!({"versions": ["1.21.4", "1.21.3"]}))
                .unwrap_or_else(|failure| panic!("{}", failure.message)),
            vec!["1.21.4", "1.21.3"]
        );
    }
}
