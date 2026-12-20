use crate::{
    config::Config,
    mirror::{self, Mirror},
    model::{CatalogQuery, Core, error, invalid, version_token},
    net,
    state::Store,
};
use gsm_network_sdk::NetworkClient;
use gsm_plugin_sdk::{CallCode, CallError};
use serde::Serialize;
use serde_json::{Map, Value, json};
use std::time::Duration;

const MOJANG_MANIFEST: &str = "https://launchermeta.mojang.com/mc/game/version_manifest_v2.json";
const PAPER_API: &str = "https://fill.papermc.io/v3/projects/paper";
pub(crate) const REQUIREMENT: &str = "[MC_JAVA_REQUIREMENT_UNVERIFIED] 无法核实所选核心、游戏版本和构建的 Java 主版本；请选择已有可信要求的构建";
const FABRIC_META: &str = "https://meta.fabricmc.net/v2";
const FABRIC_MAVEN: &str = "https://maven.fabricmc.net/net/fabricmc/fabric-installer";
const FABRIC_LOADER: &str = "https://maven.fabricmc.net/net/fabricmc/fabric-loader";
// 上游该 Installer 构建的基础类和启动器使用 Java 8；META-INF/versions/25 不提高最低要求。
const VERIFIED_FABRIC_INSTALLER: &str = "1.1.2";
const VERIFIED_FABRIC_INSTALLER_JAVA: u32 = 8;
const FORGE_PROMOTIONS: &str =
    "https://files.minecraftforge.net/net/minecraftforge/forge/promotions_slim.json";
const FORGE_MAVEN: &str = "https://maven.minecraftforge.net/net/minecraftforge/forge";
// 这些旧版原版的详情没有 javaVersion；它们与同期 Forge 在受管 Java 8 上运行。
const LEGACY_JAVA_UNSPECIFIED: [&str; 4] = ["1.6.1", "1.6.2", "1.6.3", "1.6.4"];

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
    #[serde(skip)]
    pub(crate) java_major: Option<u32>,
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
    /// 1.12.2 之前的安装器只从当前目录安装服务端，不接受目标目录参数。
    #[serde(skip)]
    pub(crate) legacy_installer: bool,
}

pub(crate) enum Plan {
    Vanilla(VanillaVersion),
    Paper(PaperArtifact),
    Fabric(FabricPlan, Option<u32>),
    Forge(ForgePlan, Option<u32>),
}

impl Plan {
    pub(crate) fn build(&self) -> Option<String> {
        match self {
            Self::Vanilla(_) => None,
            Self::Paper(value) => Some(value.build.to_string()),
            Self::Fabric(value, _) => Some(value.loader.clone()),
            Self::Forge(value, _) => Some(value.version.clone()),
        }
    }

    pub(crate) fn major(&self) -> Option<u32> {
        match self {
            Self::Vanilla(value) => Some(value.java_major),
            Self::Paper(value) => value.java_major,
            Self::Fabric(_, major) | Self::Forge(_, major) => *major,
        }
    }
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
            let plan = self
                .plan(query.core, version, query.build.as_deref())
                .await?;
            output.insert("build".into(), json!(plan.build()));
            if let Some(major) = plan.major() {
                output.insert("javaMajor".into(), json!(major));
            } else {
                output.insert("javaRequirementError".into(), json!(REQUIREMENT));
            }
            let (key, value) = match plan {
                Plan::Vanilla(detail) => ("server", json!(detail.server)),
                Plan::Paper(artifact) => ("artifact", json!(artifact)),
                Plan::Fabric(plan, _) => ("fabric", json!(plan)),
                Plan::Forge(plan, _) => ("forge", json!(plan)),
            };
            output.insert(key.into(), value);
        }
        Ok(Value::Object(output))
    }

    pub(crate) async fn plan(
        &self,
        core: Core,
        version: &str,
        build: Option<&str>,
    ) -> Result<Plan, CallError> {
        Ok(match core {
            Core::Bedrock => {
                return Err(invalid("Bedrock 版本请使用 bedrock.catalog 查询"));
            }
            Core::Vanilla => Plan::Vanilla(self.vanilla(version).await?),
            Core::Paper => {
                let mut artifact = self.paper_artifact(version, build).await?;
                // Paper 的 Java 要求高于同版原版，按 Paper 官方版本矩阵而不是 Mojang 字段。
                artifact.java_major = paper_java_major(version);
                Plan::Paper(artifact)
            }
            Core::Fabric => {
                let mut plan = self.fabric_plan(version, build).await?;
                let loader = &plan.loader;
                let url = format!("{FABRIC_LOADER}/{loader}/fabric-loader-{loader}.json");
                let key = format!("fabric.java.{loader}");
                let (game, metadata) = tokio::join!(
                    self.vanilla(version),
                    self.json(&url, &key, "Fabric Loader Java 元数据获取")
                );
                let major = metadata
                    .ok()
                    .and_then(|value| fabric_java(&value))
                    .zip(game.ok())
                    .map(|(loader, game)| {
                        loader
                            .max(game.java_major)
                            .max(VERIFIED_FABRIC_INSTALLER_JAVA)
                    });
                plan.installer_version = VERIFIED_FABRIC_INSTALLER.into();
                plan.installer_url = format!(
                    "{FABRIC_MAVEN}/{VERIFIED_FABRIC_INSTALLER}/fabric-installer-{VERIFIED_FABRIC_INSTALLER}.jar"
                );
                Plan::Fabric(plan, major)
            }
            Core::Forge => {
                let plan = self.forge_plan(version, build).await?;
                let major = if plan.installer_sha1.is_some() {
                    let (game, loader, core) = tokio::join!(
                        self.vanilla(version),
                        self.forge_component_java(&plan.tag, "fmlloader"),
                        self.forge_component_java(&plan.tag, "fmlcore")
                    );
                    // 1.17 起组件模块声明实际所需 Java；更早的 Forge 没有模块元数据，
                    // 沿用同版原版的正式要求（受管 Java 8），不从缺失的字段推断。
                    let component = loader.zip(core).map(|(loader, core)| loader.max(core));
                    game.ok().map(|game| {
                        component.map_or(game.java_major, |required| game.java_major.max(required))
                    })
                } else {
                    None
                };
                Plan::Forge(plan, major)
            }
        })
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
            Core::Bedrock => return Err(invalid("Bedrock 版本请使用 bedrock.catalog 查询")),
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
            Core::Bedrock => return Err(invalid("Bedrock 版本请使用 bedrock.catalog 查询")),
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
        if detail.get("id").and_then(Value::as_str) != Some(version) {
            return Err(error(
                CallCode::Unavailable,
                "Mojang 版本元数据与本次查询不一致",
            ));
        }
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
        if builds.pointer("/version/id").and_then(Value::as_str) != Some(version) {
            return Err(error(
                CallCode::Unavailable,
                "Paper 版本元数据与本次查询不一致",
            ));
        }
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
        parse_paper_build(selected, &detail)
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
        let base = format!("{version}-{forge}");
        let mut resolved = None;
        for tag in forge_tag_candidates(version, &base) {
            let installer_url = format!("{FORGE_MAVEN}/{tag}/forge-{tag}-installer.jar");
            let Ok(text) = net::get_text(
                self.client,
                &format!("{installer_url}.sha1"),
                "Forge 安装器摘要获取",
            )
            .await
            else {
                continue;
            };
            if let Some(sha1) = dense_sha1(&text) {
                resolved = Some((tag, installer_url, sha1));
                break;
            }
        }
        let (tag, installer_url, installer_sha1) = resolved.unwrap_or_else(|| {
            (
                base.clone(),
                format!("{FORGE_MAVEN}/{base}/forge-{base}-installer.jar"),
                String::new(),
            )
        });
        Ok(ForgePlan {
            version: forge,
            tag,
            installer_url,
            installer_sha1: (!installer_sha1.is_empty()).then_some(installer_sha1),
            legacy_installer: legacy_forge_installer(version),
        })
    }

    async fn forge_component_java(&self, tag: &str, component: &str) -> Option<u32> {
        let body = self.json(
            &format!("https://maven.minecraftforge.net/net/minecraftforge/{component}/{tag}/{component}-{tag}.module"),
            &format!("forge.java.{component}.{tag}"), "Forge 构建 Java 元数据获取",
        ).await.ok()?;
        forge_java(&body, component, tag)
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
        Core::Bedrock => "bedrock",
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
        .filter(|major| (1..=64).contains(major))
        .or_else(|| {
            // 字段缺失与字段存在但无效要区分：只给明确缺少该字段的历史正式版补基线。
            detail
                .get("javaVersion")
                .is_none()
                .then(|| legacy_java_major(detail.get("id").and_then(Value::as_str)?))?
        })
        .ok_or_else(|| error(CallCode::Unavailable, REQUIREMENT))?;
    Ok(VanillaVersion {
        server: ServerFile {
            url: url.to_owned(),
            sha1: sha1.to_ascii_lowercase(),
            size,
        },
        java_major,
    })
}

fn legacy_java_major(version: &str) -> Option<u32> {
    LEGACY_JAVA_UNSPECIFIED.contains(&version).then_some(8)
}

fn mc_numbers(version: &str) -> Vec<u32> {
    version
        .split('.')
        .map_while(|part| {
            let digits: String = part.chars().take_while(|ch| ch.is_ascii_digit()).collect();
            if digits.is_empty() {
                None
            } else {
                digits.parse::<u32>().ok()
            }
        })
        .collect()
}

/// Paper 官方要求与原版不同：Java 16 只用于 1.16.5，1.12–1.16.4 仍需 Java 11。
pub(crate) fn paper_java_major(version: &str) -> Option<u32> {
    let numbers = mc_numbers(version);
    let major = *numbers.first()?;
    let minor = *numbers.get(1)?;
    let patch = numbers.get(2).copied().unwrap_or(0);
    if major == 26 {
        return Some(25);
    }
    if major != 1 {
        return None;
    }
    match minor {
        7..=11 => Some(8),
        12..=15 => Some(11),
        16 if patch >= 5 => Some(16),
        16 => Some(11),
        17..=19 => Some(17),
        20..=21 => Some(21),
        _ => None,
    }
}

fn legacy_forge_installer(version: &str) -> bool {
    let numbers = mc_numbers(version);
    if numbers.first() != Some(&1) {
        return false;
    }
    let minor = numbers.get(1).copied().unwrap_or(0);
    let patch = numbers.get(2).copied().unwrap_or(0);
    (minor, patch) < (12, 2)
}

/// 旧版 Forge 的 Maven 坐标会带 `-<mc>`、`-mc172` 等后缀；先核对摘要再采用。
fn forge_tag_candidates(minecraft: &str, base: &str) -> Vec<String> {
    let mut candidates = vec![base.to_owned()];
    let suffixes: Vec<String> = match minecraft {
        "1.7.2" => vec!["-mc172".into(), "-1.7.2".into()],
        "1.10" => vec!["-1.10.0".into(), "-1.10".into()],
        _ => vec![format!("-{minecraft}")],
    };
    candidates.extend(suffixes.into_iter().map(|suffix| format!("{base}{suffix}")));
    candidates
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
        .and_then(Value::as_object)
        .ok_or_else(|| error(CallCode::Unavailable, "PaperMC 版本清单缺少 versions"))?;
    let ids: Vec<String> = versions
        .values()
        .rev()
        .filter_map(Value::as_array)
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect();
    if ids.is_empty() {
        return Err(error(CallCode::Unavailable, "PaperMC 版本清单为空"));
    }
    Ok(ids)
}

fn paper_build_ids(body: &Value) -> Result<Vec<u32>, CallError> {
    // v3 实际返回构建对象数组；兼容带 builds 包装的旧响应与纯编号测试夹具。
    let builds = match body {
        Value::Array(items) => items,
        _ => body
            .get("builds")
            .and_then(Value::as_array)
            .ok_or_else(|| error(CallCode::Unavailable, "Paper 构建列表缺少 builds"))?,
    };
    let mut ids: Vec<u32> = builds
        .iter()
        .filter_map(|item| match item {
            Value::Number(number) => number.as_u64(),
            Value::Object(_) => item.get("id").and_then(Value::as_u64),
            _ => None,
        })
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

fn parse_paper_build(selected: u32, body: &Value) -> Result<PaperArtifact, CallError> {
    if body.get("id").and_then(Value::as_u64) != Some(u64::from(selected)) {
        return Err(error(
            CallCode::Unavailable,
            "Paper 构建详情不对应选择的构建号",
        ));
    }
    let application = body
        .pointer("/downloads/server:default")
        .ok_or_else(|| error(CallCode::Unavailable, "Paper 构建详情缺少服务端下载"))?;
    let name = application
        .get("name")
        .and_then(Value::as_str)
        .filter(|name| {
            name.starts_with("paper-")
                && name.ends_with(".jar")
                && name.len() <= 128
                && name
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'.' | b'_' | b'+'))
        })
        .ok_or_else(|| error(CallCode::Unavailable, "Paper 构建返回了不可用的文件名"))?;
    let sha256 = application
        .pointer("/checksums/sha256")
        .and_then(Value::as_str)
        .filter(|value| value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit()))
        .ok_or_else(|| error(CallCode::Unavailable, "Paper 构建详情缺少 SHA-256"))?
        .to_ascii_lowercase();
    let url = format!("https://fill-data.papermc.io/v1/objects/{sha256}/{name}");
    if application.get("url").and_then(Value::as_str) != Some(&url) {
        return Err(error(
            CallCode::Unavailable,
            "Paper 构建的下载地址与官方摘要对象不一致",
        ));
    }
    Ok(PaperArtifact {
        build: selected,
        file: name.into(),
        url,
        sha256,
        size: application.get("size").and_then(Value::as_u64).unwrap_or(0),
        java_major: None,
    })
}

fn java_number(value: &Value) -> Option<u32> {
    u32::try_from(value.as_u64()?)
        .ok()
        .filter(|major| (1..=64).contains(major))
}

fn fabric_java(body: &Value) -> Option<u32> {
    let main = body.pointer("/mainClass/server")?.as_str()?;
    (!main.is_empty() && body.get("version")?.as_u64() == Some(2))
        .then(|| java_number(body.get("min_java_version")?))
        .flatten()
}

fn forge_java(body: &Value, component: &str, tag: &str) -> Option<u32> {
    if body.pointer("/component/group")?.as_str()? != "net.minecraftforge"
        || body.pointer("/component/module")?.as_str()? != component
        || body.pointer("/component/version")?.as_str()? != tag
    {
        return None;
    }
    let mut runtimes = body.get("variants")?.as_array()?.iter().filter(|variant| {
        variant
            .pointer("/attributes/org.gradle.usage")
            .and_then(Value::as_str)
            == Some("java-runtime")
            && variant
                .pointer("/attributes/org.gradle.category")
                .and_then(Value::as_str)
                == Some("library")
    });
    let requirement = java_number(
        runtimes
            .next()?
            .pointer("/attributes/org.gradle.jvm.version")?,
    )?;
    runtimes
        .all(|value| {
            value
                .pointer("/attributes/org.gradle.jvm.version")
                .and_then(java_number)
                == Some(requirement)
        })
        .then_some(requirement)
}

fn fabric_loader(body: &Value, requested: Option<&str>) -> Result<String, CallError> {
    let items = body
        .as_array()
        .ok_or_else(|| error(CallCode::Unavailable, "Fabric loader 清单不是数组"))?;
    let mut stable = None;
    let mut any = None;
    for item in items {
        let Some(version) = item
            .pointer("/loader/version")
            .and_then(Value::as_str)
            .filter(|version| version_token(version))
        else {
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
    version_token(version)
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

pub(crate) fn dense_sha1(text: &str) -> Option<String> {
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
        assert_eq!(
            paper_build_ids(&json!([{"id": 196}, {"id": "bad"}, {"id": 18}]))
                .unwrap_or_else(|failure| panic!("{}", failure.message)),
            vec![18, 196]
        );
        assert!(paper_build_ids(&json!({"builds": []})).is_err());
        assert!(paper_build_ids(&json!([])).is_err());
        assert!(paper_build_ids(&json!({})).is_err());
        let sha256 = "a".repeat(64);
        let detail = json!({"id":232,"downloads": {"server:default": {
            "name": "paper-1.21.4-232.jar", "checksums":{"sha256":sha256},
            "url":format!("https://fill-data.papermc.io/v1/objects/{sha256}/paper-1.21.4-232.jar")
        }}});
        let verified =
            parse_paper_build(232, &detail).unwrap_or_else(|failure| panic!("{}", failure.message));
        assert_eq!(verified.file, "paper-1.21.4-232.jar");
        assert_eq!(verified.java_major, None);
        assert!(parse_paper_build(231, &detail).is_err());
        let mut bad = detail;
        bad["downloads"]["server:default"]["name"] = json!("../x.jar");
        assert!(parse_paper_build(232, &bad).is_err());
    }

    #[test]
    fn paper_java_requirement_follows_the_paper_version_matrix() {
        for (version, expected) in [
            ("1.7.10", Some(8)),
            ("1.11.2", Some(8)),
            ("1.12", Some(11)),
            ("1.13-pre7", Some(11)),
            ("1.16.4", Some(11)),
            ("1.16.5", Some(16)),
            ("1.17", Some(17)),
            ("1.19.4", Some(17)),
            ("1.20", Some(21)),
            ("1.21.11-pre3", Some(21)),
            ("26.1", Some(25)),
            ("26.4-rc-1", Some(25)),
            ("26.4.1", Some(25)),
            ("1.6.4", None),
            ("27.0", None),
        ] {
            assert_eq!(paper_java_major(version), expected, "{version}");
        }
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
    fn exact_loader_metadata_never_extrapolates_from_release_range() {
        let fabric = json!({"version":2,"min_java_version":21,"mainClass":{"server":"KnotServer"}});
        assert_eq!(fabric_java(&fabric), Some(21));
        assert_eq!(
            fabric_java(&json!({"version":2,"mainClass":{"server":"KnotServer"}})),
            None
        );
        let mut forge = json!({"component":{"group":"net.minecraftforge","module":"fmlloader","version":"1.20.1-47.2.0"},
            "variants":[{"attributes":{"org.gradle.usage":"java-api","org.gradle.jvm.version":8}},
                {"attributes":{"org.gradle.usage":"java-runtime","org.gradle.category":"library","org.gradle.jvm.version":17}}]});
        assert_eq!(forge_java(&forge, "fmlloader", "1.20.1-47.2.0"), Some(17));
        // 1.20.3 起同一组件还发布 documentation 变体，它没有 jvm.version，不能据此否决运行时要求。
        forge["variants"]
            .as_array_mut()
            .unwrap()
            .push(json!({"attributes":{
                "org.gradle.usage":"java-runtime","org.gradle.category":"documentation"
            }}));
        assert_eq!(forge_java(&forge, "fmlloader", "1.20.1-47.2.0"), Some(17));
        assert_eq!(forge_java(&forge, "fmlcore", "1.20.1-47.2.0"), None);
        assert_eq!(forge_java(&forge, "fmlloader", "1.20.1-47.2.1"), None);
        forge["variants"][1]["attributes"]["org.gradle.jvm.version"] = json!("17");
        assert_eq!(forge_java(&forge, "fmlloader", "1.20.1-47.2.0"), None);
        forge["variants"][1]["attributes"]["org.gradle.jvm.version"] = json!(17);
        forge["variants"].as_array_mut().unwrap().push(json!({"attributes":{
            "org.gradle.usage":"java-runtime","org.gradle.category":"library","org.gradle.jvm.version":21
        }}));
        assert_eq!(forge_java(&forge, "fmlloader", "1.20.1-47.2.0"), None);
    }

    #[test]
    fn legacy_forge_coordinates_and_installer_styles_are_bounded() {
        assert_eq!(
            forge_tag_candidates("1.16.5", "1.16.5-36.2.34"),
            vec!["1.16.5-36.2.34", "1.16.5-36.2.34-1.16.5"]
        );
        assert_eq!(
            forge_tag_candidates("1.7.10", "1.7.10-10.13.4.1614"),
            vec!["1.7.10-10.13.4.1614", "1.7.10-10.13.4.1614-1.7.10"]
        );
        assert_eq!(
            forge_tag_candidates("1.7.2", "1.7.2-10.12.2.1161"),
            vec![
                "1.7.2-10.12.2.1161",
                "1.7.2-10.12.2.1161-mc172",
                "1.7.2-10.12.2.1161-1.7.2"
            ]
        );
        assert_eq!(
            forge_tag_candidates("1.10", "1.10-12.18.0.2000"),
            vec![
                "1.10-12.18.0.2000",
                "1.10-12.18.0.2000-1.10.0",
                "1.10-12.18.0.2000-1.10"
            ]
        );
        for version in ["1.5.2", "1.6.4", "1.7.10", "1.11.2", "1.12", "1.12.1"] {
            assert!(legacy_forge_installer(version), "{version}");
        }
        for version in ["1.12.2", "1.13.2", "1.16.5", "1.21.11", "26.4.1"] {
            assert!(!legacy_forge_installer(version), "{version}");
        }
    }

    #[test]
    fn legacy_mojang_metadata_only_falls_back_when_the_field_is_absent() {
        let detail = |id: &str, java: &str| {
            let mut value = json!({
                "id": id,
                "downloads": {"server": {"url": "https://piston.example/server.jar", "sha1": "ABCD", "size": 5}}
            });
            if !java.is_empty() {
                value["javaVersion"] = serde_json::from_str(java).unwrap();
            }
            value
        };
        let legacy = parse_version_detail(&detail("1.6.4", ""))
            .unwrap_or_else(|failure| panic!("{}", failure.message));
        assert_eq!(legacy.java_major, 8);
        assert_eq!(
            parse_version_detail(&detail("1.6.3", ""))
                .unwrap_or_else(|failure| panic!("{}", failure.message))
                .java_major,
            8
        );
        let declared = parse_version_detail(&detail("1.16.5", r#"{"majorVersion":8}"#))
            .unwrap_or_else(|failure| panic!("{}", failure.message));
        assert_eq!(declared.java_major, 8);
        assert!(parse_version_detail(&detail("1.6.4", "null")).is_err());
        assert!(parse_version_detail(&detail("1.6.4", r#"{"majorVersion":"bad"}"#)).is_err());
        assert!(parse_version_detail(&detail("1.7.10", "")).is_err());
        assert!(
            parse_version_detail(&detail("1.6.4", r#"{"majorVersion":21}"#))
                .is_ok_and(|parsed| parsed.java_major == 21)
        );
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
            paper_version_ids(&json!({"versions": {"1.21":["1.21.4", "1.21.3"]}}))
                .unwrap_or_else(|failure| panic!("{}", failure.message)),
            vec!["1.21.4", "1.21.3"]
        );
    }
}
