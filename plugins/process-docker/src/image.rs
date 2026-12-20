//! 镜像引用和 Engine 回执的纯校验；不使用 Panel 目录作为允许列表。
use serde::{Deserialize, Deserializer};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{collections::BTreeMap, fs::File, io, path::Path};

pub const ENGINE_CHANGED: &str = "[IMAGE_ENGINE] 目标 Engine 身份或平台已变化，请重新探测后再试";
pub const MISSING: &str = "[IMAGE_MISSING] 未找到准确镜像标签，请刷新列表";
pub const CHANGED: &str = "[IMAGE_CHANGED] 镜像标签或 ID 已变化，请刷新后重新确认";
pub const IN_USE: &str = "[IMAGE_IN_USE] 仍有实例配置或容器引用目标镜像，未移除";
pub const UNAVAILABLE: &str =
    "[IMAGE_UNAVAILABLE] 未能核实镜像或容器清单，未移除，请检查 Engine 后刷新";
pub const UNKNOWN: &str =
    "[IMAGE_OUTCOME_UNKNOWN] 未确认标签移除结果，请核对原任务与镜像清单，不要重发";

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct Remove {
    pub reference: String,
    pub engine_id: String,
    pub expected_image_id: String,
}

impl Remove {
    pub fn validate(&self) -> Result<(), &'static str> {
        if split(&self.reference).is_none() || !digest(&self.expected_image_id) {
            return Err("移除需要明确镜像标签和完整的 sha256 镜像 ID");
        }
        if !valid_engine_id(&self.engine_id) {
            return Err("移除需要有效的 Engine 标识，请重新探测后再试");
        }
        Ok(())
    }

    pub fn tag(&self) -> String {
        named(&self.reference)
    }
}

fn named(reference: &str) -> String {
    // 总是传仓库和标签，避免 Engine 把形似 sha256:… 的标签当成镜像 ID。
    match reference.split_once('/') {
        None => format!("docker.io/library/{reference}"),
        Some(("docker.io" | "index.docker.io", tail)) if !tail.contains('/') => {
            format!("docker.io/library/{tail}")
        }
        Some(("index.docker.io", tail)) => format!("docker.io/{tail}"),
        Some((prefix, _)) if prefix == "localhost" || prefix.contains(['.', ':']) => {
            reference.into()
        }
        Some(_) => format!("docker.io/{reference}"),
    }
}

pub fn valid_engine_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 256
        && !value.chars().any(|c| c.is_whitespace() || c.is_control())
}

pub fn container_uses(containers: &[Value], expected: &str) -> Result<bool, &'static str> {
    let mut used = false;
    for item in containers {
        let id = item["ImageID"]
            .as_str()
            .filter(|s| digest(s))
            .ok_or(UNAVAILABLE)?;
        used |= id == expected;
    }
    Ok(used)
}

pub fn configuration_uses(config: &str, request: &Remove, prior: &Value, tags: &[String]) -> bool {
    let target = request.tag();
    if let Some((repo, digest)) = config.split_once('@') {
        let target_repo = split(&target).expect("已校验的标签").0;
        return named(&format!("{repo}:latest")) == format!("{target_repo}:latest")
            && !tags.iter().any(|tag| {
                tag != &target && split(tag).is_some_and(|(repo, _)| repo == target_repo)
            })
            && prior["RepoDigests"].as_array().is_some_and(|digests| {
                digests.iter().any(|value| {
                    value
                        .as_str()
                        .and_then(|s| s.split_once('@'))
                        .is_some_and(|(r, d)| {
                            d == digest
                                && named(&format!("{r}:latest")) == format!("{target_repo}:latest")
                        })
                })
            });
    }
    let tag = if split(config).is_some() {
        named(config)
    } else {
        named(&format!("{config}:latest"))
    };
    let id = config.strip_prefix("sha256:").unwrap_or(config);
    target == tag
        || (tags.len() == 1 && !id.is_empty() && request.expected_image_id[7..].starts_with(id))
}

pub fn verified_tags(reply: &Value) -> Result<Vec<String>, &'static str> {
    reply["RepoTags"]
        .as_array()
        .ok_or(UNAVAILABLE)?
        .iter()
        .map(|tag| {
            tag.as_str()
                .filter(|tag| split(tag).is_some())
                .map(named)
                .ok_or(UNAVAILABLE)
        })
        .collect()
}

pub fn verify_removed_receipt(reply: &[Value], request: &Remove, others: &[String]) -> bool {
    let target = request.tag();
    let target_repo = split(&target).expect("已校验的标签").0;
    let mut found = false;
    let mut deleted = false;
    let mut deleted_expected = false;
    for event in reply {
        let Some(event) = event.as_object().filter(|e| e.len() == 1) else {
            return false;
        };
        if let Some(tag) = event.get("Untagged").and_then(Value::as_str) {
            if named(tag) == target {
                found = true;
            } else if !tag.split_once('@').is_some_and(|(repo, id)| {
                named(&format!("{repo}:latest")) == format!("{target_repo}:latest") && digest(id)
            }) {
                return false;
            }
        } else if let Some(id) = event
            .get("Deleted")
            .and_then(Value::as_str)
            .filter(|id| digest(id))
        {
            deleted = true;
            deleted_expected |= id == request.expected_image_id;
        } else {
            return false;
        }
    }
    found && (!deleted || (others.is_empty() && deleted_expected))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct Pull {
    pub reference: String,
    #[serde(default)]
    pub update: bool,
    pub engine_id: Option<String>,
}

impl Pull {
    pub fn validate(&self) -> Result<(), &'static str> {
        if split(&self.reference).is_none() {
            return Err("拉取需要完整镜像引用及明确标签");
        }
        if (self.update && self.engine_id.is_none())
            || self.engine_id.as_deref().is_some_and(|id| {
                id.is_empty()
                    || id.len() > 256
                    || id.chars().any(|c| c.is_whitespace() || c.is_control())
            })
        {
            return Err("更新镜像需要有效的 Engine 标识，请重新探测后再试");
        }
        Ok(())
    }

    pub fn needs_pull(&self, installed: bool) -> Result<bool, &'static str> {
        if self.update && !installed {
            return Err("[IMAGE_MISSING] 更新前未找到目标标签，请刷新后选择安装");
        }
        Ok(self.update || !installed)
    }
}

pub fn receipt(mut image: Value, prior: Option<&Value>) -> Value {
    image["alreadyInstalled"] = json!(prior.is_some());
    image["updated"] = json!(prior.is_some_and(|old| old["id"] != image["id"]));
    image
}

pub fn lock(state: &Path, reference: &str) -> io::Result<(File, File)> {
    let open = |name: &str| {
        File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(state.join(name))
    };
    // 旧 Worker 独占全局锁；新代共享该锁，再独占规范化标签，避免跨代或别名并发。
    let legacy = open("docker-pull.lock")?;
    fs2::FileExt::try_lock_shared(&legacy)?;
    let key = Sha256::digest(canonical(reference).as_bytes());
    let tag = open(&format!("docker-pull-{key:x}.lock"))?;
    fs2::FileExt::try_lock_exclusive(&tag)?;
    Ok((legacy, tag))
}

pub fn check_engine(info: &Value, expected: &str) -> Result<(), &'static str> {
    if info["ID"] != expected
        || info["OSType"] != "linux"
        || !matches!(info["Architecture"].as_str(), Some("x86_64" | "amd64"))
    {
        return Err(ENGINE_CHANGED);
    }
    Ok(())
}

pub fn split(reference: &str) -> Option<(&str, &str)> {
    let (repo, tag) = reference.rsplit_once(':')?;
    let mut parts = repo.split('/');
    let first = parts.next()?;
    let valid = |s: &str| {
        !s.is_empty()
            && s.bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"._-".contains(&b))
            && s != "."
            && s != ".."
    };
    let registry = if let Some((host, port)) = first.split_once(':') {
        if !repo.contains('/') || port.parse::<u16>().ok()? == 0 {
            return None;
        }
        host
    } else {
        first
    };
    if repo.len() > 255
        || !valid(registry)
        || !parts.all(valid)
        || tag.len() > 128
        || tag.is_empty()
        || tag.starts_with(['.', '-'])
        || !tag
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
    {
        return None;
    }
    Some((repo, tag))
}
fn canonical(tag: &str) -> String {
    let tag = tag
        .strip_prefix("docker.io/")
        .or_else(|| tag.strip_prefix("index.docker.io/"))
        .unwrap_or(tag);
    if tag.contains('/') {
        tag.to_string()
    } else {
        format!("library/{tag}")
    }
}
pub fn digest(value: &str) -> bool {
    value.strip_prefix("sha256:").is_some_and(|v| {
        v.len() == 64
            && v.bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    })
}
pub fn inspect(reference: &str, reply: &Value) -> Result<Value, &'static str> {
    let id = reply["Id"]
        .as_str()
        .filter(|s| digest(s))
        .ok_or("Engine 未返回完整镜像 ID")?;
    // 不能仅去掉 docker.io/：Hub 下同名命名空间并不等于显式指定的第三方仓库。
    let target = named(reference);
    if !reply["RepoTags"].as_array().is_some_and(|tags| {
        tags.iter()
            .filter_map(Value::as_str)
            .any(|s| named(s) == target)
    }) {
        return Err("本地镜像不包含所请求的准确标签，请刷新列表");
    }
    if reply["Os"] != "linux" || reply["Architecture"] != "amd64" {
        return Err("镜像平台不是 linux/amd64，未确认为可用");
    }
    let repo = split(reference).ok_or("镜像引用缺少标签")?.0;
    let digests: Vec<_> = reply["RepoDigests"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .filter(|v| {
            v.split_once('@')
                .is_some_and(|(r, d)| named(r) == named(repo) && digest(d))
        })
        .collect();
    Ok(json!({"reference":reference,"id":id,"platform":"linux/amd64","digests":digests}))
}
/// 创建助手容器前按完整 ID 核对本地镜像。没有部署记录的实例可能使用任意仓库的镜像，
/// 不按标签限制；但助手执行固定的 amd64 程序，所以仍要求 linux/amd64。
pub fn inspect_id(id: &str, reply: &Value) -> Result<Value, &'static str> {
    if !digest(id) || reply["Id"] != id || reply["Os"] != "linux" {
        return Err("Engine 未返回所请求的完整本地镜像");
    }
    if reply["Architecture"] != "amd64" {
        return Err(UNSUPPORTED_ABI);
    }
    Ok(json!({"id":id}))
}

const UNSUPPORTED_ABI: &str = "受管发布助手只支持 linux/amd64 镜像";

// 镜像回执是平台无关的数据；放在纯校验模块，允许非 Linux 测试构建使用。
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub(crate) struct ImageMetadata {
    #[serde(rename = "Id")]
    pub(crate) id: String,
    pub(crate) architecture: String,
    pub(crate) os: String,
    #[serde(default, deserialize_with = "null_to_default")]
    pub(crate) config: ImageConfig,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub(crate) struct ImageConfig {
    /// 镜像 `USER` 指定的默认运行用户；容器未指定 `User` 时按它运行，仍为空即 root。
    #[serde(default, deserialize_with = "null_to_default")]
    pub(crate) user: String,
    /// 镜像 `VOLUME` 声明的容器内路径。创建容器时没有显式绑定的声明会生成匿名卷。
    #[serde(default, deserialize_with = "null_to_default")]
    pub(crate) volumes: BTreeMap<String, Value>,
}

fn null_to_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de> + Default,
{
    Ok(Option::<T>::deserialize(deserializer)?.unwrap_or_default())
}

/// 没有部署记录的受管发布对助手镜像的要求，在创建助手容器之前按镜像元数据核对：
/// - `publish_mod.pl` 写死了 amd64 的 `fsync`、`linkat` 系统调用号，其他 ABI 即使身份正确也不能执行；
/// - 助手只显式绑定 `/data` 和一个只读文件，镜像声明的其他 `VOLUME` 会在创建时生成匿名卷，
///   位于 `/data` 之下的卷还会遮蔽要写入的加载器目录。
pub fn helper_policy(image: &ImageMetadata, id: &str) -> Result<(), &'static str> {
    if !digest(id) || image.id != id || image.os != "linux" {
        return Err("Engine 未返回所请求的完整本地镜像");
    }
    if image.architecture != "amd64" {
        return Err(UNSUPPORTED_ABI);
    }
    if image.config.volumes.keys().any(|path| path != "/data") {
        return Err("镜像声明的 VOLUME 会在助手容器上生成匿名卷");
    }
    Ok(())
}

/// 把 Docker 的运行用户写成确定的 `uid:gid`。空值按 Docker 语义是 root（`0:0`）；
/// 只给 uid、使用用户名或附带附加组时，不进入镜像就无法核实属组，返回 `None`。
pub fn numeric_user(spec: &str) -> Option<(u32, u32)> {
    if spec.is_empty() {
        return Some((0, 0));
    }
    let number = |part: &str| {
        (!part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()))
            .then(|| part.parse::<u32>().ok())
            .flatten()
    };
    let (uid, gid) = spec.split_once(':')?;
    Some((number(uid)?, number(gid)?))
}

/// 原容器实际的运行用户：容器自己声明的 `User` 优先，未声明时沿用镜像的默认用户，都为空即 root。
pub fn original_user<'a>(container: Option<&'a str>, image: &'a ImageConfig) -> &'a str {
    container
        .filter(|user| !user.is_empty())
        .unwrap_or(image.user.as_str())
}

impl ImageConfig {
    /// 镜像 `VOLUME` 声明中会被给定判定函数选中的容器内路径。
    pub fn volumes_matching(&self, covers: impl Fn(&str) -> bool) -> Option<&str> {
        self.volumes
            .keys()
            .map(String::as_str)
            .find(|path| covers(path))
    }
}
pub fn failure(text: &str) -> &'static str {
    let text = text.to_ascii_lowercase();
    if text.contains("denied") || text.contains("unauthorized") {
        "仓库拒绝访问，请核对镜像访问权限"
    } else if text.contains("no matching manifest") {
        "仓库未提供匹配 linux/amd64 的镜像"
    } else if text.contains("manifest unknown") || text.contains("not found") {
        "镜像源未找到该标签，请核对发布状态或镜像代理"
    } else if text.contains("timeout")
        || text.contains("connection")
        || text.contains("no such host")
        || text.contains("tls")
    {
        "镜像源连接或 TLS 校验失败，请检查网络和加速器后重试"
    } else {
        "Engine 拉取失败，请核对本机 Docker 服务日志、镜像源和标签"
    }
}

#[derive(Debug, PartialEq)]
pub enum FrameError {
    Failed(&'static str),
    Uncertain(&'static str),
}

#[derive(Default)]
pub struct Progress {
    layers: std::collections::HashMap<String, u64>,
    pub bytes: u64,
    pub complete: bool,
}
impl Progress {
    pub fn event(&mut self, line: &[u8], update: bool) -> Result<&'static str, FrameError> {
        // 更新已派发时，坏帧不能证明标签未改变；保留旧安装的失败分类。
        let invalid = |reason| {
            if update {
                FrameError::Uncertain(reason)
            } else {
                FrameError::Failed(reason)
            }
        };
        let event: Value = serde_json::from_slice(line).map_err(|_| invalid("拉取回执格式错误"))?;
        if event.get("error").is_some() || event.get("errorDetail").is_some() {
            let message = event["error"]
                .as_str()
                .filter(|s| !update || !s.trim().is_empty())
                .or_else(|| event["errorDetail"]["message"].as_str())
                .unwrap_or_default();
            if update && message.trim().is_empty() {
                return Err(invalid("拉取错误回执不完整"));
            }
            return Err(FrameError::Failed(failure(message)));
        }
        let status = event["status"]
            .as_str()
            .filter(|s| !update || !s.trim().is_empty())
            .ok_or_else(|| invalid("拉取回执缺少状态"))?;
        if status.starts_with("Status: Downloaded newer image for ")
            || status.starts_with("Status: Image is up to date for ")
        {
            self.complete = true;
            return Ok("verifying");
        }
        if status == "Downloading" {
            if let (Some(id), Some(n)) = (
                event["id"].as_str(),
                event["progressDetail"]["current"].as_u64(),
            ) {
                if id.len() > 128 || self.layers.len() > 10000 {
                    return Err(invalid("镜像分层回执超出限制"));
                }
                let old = self.layers.entry(id.into()).or_default();
                self.bytes = self
                    .bytes
                    .checked_add(n.saturating_sub(*old))
                    .ok_or_else(|| invalid("分层字节数溢出"))?;
                *old = (*old).max(n);
            }
            Ok("downloading")
        } else if status == "Extracting" {
            Ok("extracting")
        } else {
            Ok("pulling")
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn explicit_update_requires_engine_and_existing_tag() {
        let mut request: Pull = serde_json::from_value(json!({"reference":"org/app:v1"})).unwrap();
        assert!(request.validate().is_ok());
        assert_eq!(request.needs_pull(true), Ok(false));
        assert_eq!(request.needs_pull(false), Ok(true));
        request.update = true;
        assert!(request.validate().is_err());
        request.engine_id = Some("target".into());
        assert!(request.validate().is_ok());
        assert!(
            request
                .needs_pull(false)
                .unwrap_err()
                .contains("[IMAGE_MISSING]")
        );
        assert_eq!(request.needs_pull(true), Ok(true));
        let mut info = json!({"ID":"target","Architecture":"x86_64","OSType":"linux"});
        assert!(check_engine(&info, "target").is_ok());
        assert_eq!(check_engine(&info, "another"), Err(ENGINE_CHANGED));
        info["Architecture"] = json!("arm64");
        assert_eq!(check_engine(&info, "target"), Err(ENGINE_CHANGED));
        let old = json!({"id":"old"});
        let first = receipt(old.clone(), None);
        assert_eq!(first["alreadyInstalled"], false);
        assert_eq!(first["updated"], false);
        let same = receipt(old.clone(), Some(&old));
        assert_eq!(same["alreadyInstalled"], true);
        assert_eq!(same["updated"], false);
        let changed = receipt(json!({"id":"new"}), Some(&old));
        assert_eq!(changed["alreadyInstalled"], true);
        assert_eq!(changed["updated"], true);
    }

    #[test]
    fn same_tag_across_workers() -> io::Result<()> {
        const KEY: &str = "GSM_TEST_PULL_LOCK_DIR";
        if let Some(dir) = std::env::var_os(KEY) {
            let state = Path::new(&dir);
            let err = lock(state, "org/app:v1").unwrap_err();
            assert_eq!(
                err.raw_os_error(),
                fs2::lock_contended_error().raw_os_error()
            );
            let _other = lock(state, "org/app:v2")?;
            return Ok(());
        }
        let tmp = tempfile::tempdir()?;
        let state = tmp.path();
        let install = lock(state, "docker.io/org/app:v1")?;
        let child = std::process::Command::new(std::env::current_exe()?)
            .args(["--exact", "image::tests::same_tag_across_workers"])
            .env(KEY, state)
            .status()?;
        assert!(child.success());
        drop(install);
        let legacy = File::options()
            .write(true)
            .open(state.join("docker-pull.lock"))?;
        fs2::FileExt::try_lock_exclusive(&legacy)?;
        assert!(lock(state, "org/app:v1").is_err());
        drop(legacy);
        let _update = lock(state, "org/app:v1")?;
        Ok(())
    }

    #[test]
    fn inspect_preserves_explicit_registry_even_with_a_like_named_hub_namespace() {
        let reference = "ghcr.io/team/game:v1";
        let hub = "docker.io/ghcr.io/team/game:v1";
        let id = format!("sha256:{}", "b".repeat(64));
        let digest = format!("ghcr.io/team/game@{id}");
        let mut reply = json!({"Id":id,"Os":"linux","Architecture":"amd64","RepoTags":[hub],
            "RepoDigests":[digest,format!("docker.io/{digest}")]});
        assert!(inspect(reference, &reply).is_err());
        reply["RepoTags"] = json!([reference]);
        assert!(inspect(hub, &reply).is_err());
        let verified = inspect(reference, &reply).unwrap();
        assert_eq!(verified["reference"], reference);
        assert_eq!(verified["digests"], json!([digest]));
    }

    #[test]
    fn ubuntu_short_tag_matches_pull_inspect_lock_and_removal() {
        let reference = "docker.io/library/ubuntu:22.04";
        let short = "ubuntu:22.04";
        let id = format!("sha256:{}", "a".repeat(64));
        let reply = json!({"Id":id,"Os":"linux","Architecture":"amd64","RepoTags":[short]});
        let pull: Pull = serde_json::from_value(json!({"reference":reference})).unwrap();
        assert!(pull.validate().is_ok());
        assert_eq!(
            split(reference),
            Some(("docker.io/library/ubuntu", "22.04"))
        );
        assert_eq!(inspect(reference, &reply).unwrap()["reference"], reference);
        assert!(inspect("docker.io/library/ubuntu:24.04", &reply).is_err());
        assert!(inspect("docker.io/other/ubuntu:22.04", &reply).is_err());
        let state = tempfile::tempdir().unwrap();
        let _tag = lock(state.path(), reference).unwrap();
        assert!(lock(state.path(), short).is_err());
        let remove = Remove {
            reference: reference.into(),
            engine_id: "fixture".into(),
            expected_image_id: id.clone(),
        };
        assert!(remove.validate().is_ok());
        let tags = verified_tags(&reply).unwrap();
        assert_eq!(tags, [remove.tag()]);
        assert!(configuration_uses(short, &remove, &reply, &tags));
        assert!(configuration_uses(reference, &remove, &reply, &tags));
        assert!(verify_removed_receipt(
            &[json!({"Untagged":short}), json!({"Deleted":id})],
            &remove,
            &[]
        ));
    }

    #[test]
    fn verifies_exact_tag_platform_and_identity() {
        let name = "docker.io/xiaozhu674/game_container:minecraft-java-latest";
        let mut v = json!({"Id":format!("sha256:{}","f".repeat(64)),"Os":"linux","Architecture":"amd64","RepoTags":["xiaozhu674/game_container:minecraft-java-latest"]});
        assert!(inspect(name, &v).is_ok());
        assert!(inspect("docker.io/xiaozhu674/game_container:steam-games-latest", &v).is_err());
        v["Architecture"] = json!("arm64");
        assert!(inspect(name, &v).is_err());
        assert!(split("repo").is_none());
        assert!(split("repo:a&tag=b").is_none());
        assert!(split("registry.example:5000/group/repo:v2").is_some());
    }
    #[test]
    fn image_ids_are_verified_by_exact_identity_without_tags_but_only_for_amd64() {
        let id = format!("sha256:{}", "c".repeat(64));
        let mut v = json!({"Id":id,"Os":"linux","Architecture":"amd64","RepoTags":[]});
        assert_eq!(inspect_id(&id, &v).unwrap()["id"], id);
        // publish_mod.pl 写死 amd64 系统调用号：arm64 原镜像即使身份正确也不能创建助手。
        v["Architecture"] = json!("arm64");
        assert!(inspect_id(&id, &v).is_err());
        v["Architecture"] = json!("amd64");
        v["Id"] = json!(format!("sha256:{}", "d".repeat(64)));
        assert!(inspect_id(&id, &v).is_err());
        v["Id"] = json!(id);
        v["Os"] = json!("windows");
        assert!(inspect_id(&id, &v).is_err());
        v["Os"] = json!("linux");
        assert!(inspect_id("sha256:abc", &v).is_err());
        assert!(inspect_id(&id.strip_prefix("sha256:").unwrap().to_owned(), &v).is_err());
    }

    fn metadata(id: &str, architecture: &str, user: &str, volumes: Value) -> ImageMetadata {
        serde_json::from_value(json!({"Id":id,"Os":"linux","Architecture":architecture,
            "Config":{"User":user,"Volumes":volumes}}))
        .unwrap()
    }

    #[test]
    fn helper_images_need_the_fixed_abi_and_no_volumes_besides_data() {
        let id = format!("sha256:{}", "a".repeat(64));
        for volumes in [json!(null), json!({}), json!({"/data":{}})] {
            assert_eq!(
                helper_policy(&metadata(&id, "amd64", "1000:1000", volumes.clone()), &id),
                Ok(()),
                "{volumes}"
            );
        }
        assert!(helper_policy(&metadata(&id, "arm64", "", json!({})), &id).is_err());
        assert!(
            helper_policy(
                &metadata(
                    &format!("sha256:{}", "b".repeat(64)),
                    "amd64",
                    "",
                    json!({})
                ),
                &id
            )
            .is_err()
        );
        let mut other_os = metadata(&id, "amd64", "", json!({}));
        other_os.os = "windows".into();
        assert!(helper_policy(&other_os, &id).is_err());
        // 任何 /data 之外的 VOLUME 都会生成匿名卷；/data 之下的还会遮蔽加载器目录。
        for volumes in [
            json!({"/cache":{}}),
            json!({"/data/mods":{}}),
            json!({"/data":{},"/tmp":{}}),
            json!({"/data/":{}}),
        ] {
            let image = metadata(&id, "amd64", "", volumes.clone());
            assert!(helper_policy(&image, &id).is_err(), "{volumes}");
        }
        let image = metadata(&id, "amd64", "", json!({"/data/mods":{},"/logs":{}}));
        assert_eq!(
            image
                .config
                .volumes_matching(|path| path.starts_with("/data/")),
            Some("/data/mods")
        );
        assert_eq!(
            image.config.volumes_matching(|path| path == "/logs"),
            Some("/logs")
        );
        assert_eq!(image.config.volumes_matching(|path| path == "/none"), None);
        // Engine 回执缺省或为 null 的配置按空处理。
        let absent: ImageMetadata =
            serde_json::from_value(json!({"Id":id,"Os":"linux","Architecture":"amd64"})).unwrap();
        assert_eq!(helper_policy(&absent, &id), Ok(()));
        let explicit: ImageMetadata = serde_json::from_value(
            json!({"Id":id,"Os":"linux","Architecture":"amd64","Config":null}),
        )
        .unwrap();
        assert_eq!(helper_policy(&explicit, &id), Ok(()));
    }

    #[test]
    fn docker_users_resolve_to_numeric_ids_or_stay_unverifiable() {
        assert_eq!(numeric_user(""), Some((0, 0)));
        assert_eq!(numeric_user("0:0"), Some((0, 0)));
        assert_eq!(numeric_user("1000:1000"), Some((1000, 1000)));
        for unverifiable in [
            "1000",
            "minecraft",
            "minecraft:minecraft",
            "1000:1000:1001",
            "+1000:1000",
            "-1:0",
            " 1000:1000",
            "4294967296:0",
            "1000:",
            ":1000",
            "0x3e8:1000",
        ] {
            assert_eq!(numeric_user(unverifiable), None, "{unverifiable:?}");
        }
        let image = |user: &str| {
            serde_json::from_value::<ImageConfig>(json!({"User":user,"Volumes":null})).unwrap()
        };
        assert_eq!(original_user(None, &image("1000:1000")), "1000:1000");
        assert_eq!(original_user(Some(""), &image("1000:1000")), "1000:1000");
        assert_eq!(original_user(Some("0:0"), &image("1000:1000")), "0:0");
        assert_eq!(original_user(None, &image("")), "");
    }

    #[test]
    fn update_needs_authoritative_error_frame_to_mark_failure() {
        let mut p = Progress::default();
        let oversized =
            json!({"status":"Downloading","id":"a".repeat(129),"progressDetail":{"current":1}});
        for line in ["{", "{}", r#"{"errorDetail":{}}"#, &oversized.to_string()] {
            assert!(matches!(
                p.event(line.as_bytes(), true),
                Err(FrameError::Uncertain(_))
            ));
            assert!(matches!(
                p.event(line.as_bytes(), false),
                Err(FrameError::Failed(_))
            ));
        }
        for update in [true, false] {
            assert_eq!(
                p.event(br#"{"errorDetail":{"message":"manifest unknown"}}"#, update),
                Err(FrameError::Failed(failure("manifest unknown")))
            );
            assert_eq!(
                p.event(br#"{"error":"denied"}"#, update),
                Err(FrameError::Failed(failure("denied")))
            );
        }
        assert!(!p.complete);
    }

    #[test]
    fn remove_targets_a_tag_and_protects_configuration_without_blocking_other_tags() {
        let id = format!("sha256:{}", "a".repeat(64));
        let request = Remove {
            reference: "org/app:latest".into(),
            engine_id: "engine".into(),
            expected_image_id: id.clone(),
        };
        let config_digest = format!("org/app@sha256:{}", "b".repeat(64));
        let mut prior = json!({"RepoTags":["org/app:latest","org/app:spare","other/repo:v1"],"RepoDigests":[config_digest]});
        let tags = verified_tags(&prior).unwrap();
        for alias in [
            "org/app",
            "docker.io/org/app:latest",
            "index.docker.io/org/app:latest",
        ] {
            assert!(configuration_uses(alias, &request, &prior, &tags));
        }
        for other in [
            "org/app:spare",
            "other/repo:v1",
            "localhost/org/app:latest",
            &id,
            &config_digest,
        ] {
            assert!(!configuration_uses(other, &request, &prior, &tags));
        }
        prior["RepoTags"] = json!(["org/app:latest"]);
        let tags = verified_tags(&prior).unwrap();
        assert!(configuration_uses(&config_digest, &request, &prior, &tags));
        assert!(configuration_uses(&id, &request, &prior, &tags));
        assert!(container_uses(&[json!({"ImageID":id,"State":"exited"})], &id).unwrap());
        assert!(container_uses(&[json!({"ImageID":id,"State":"running"})], &id).unwrap());
        assert!(container_uses(&[json!({"State":"exited"})], &id).is_err());
        let id_shaped = Remove {
            reference: id.clone(),
            ..request
        };
        assert!(id_shaped.validate().is_ok());
        assert_eq!(id_shaped.tag(), format!("docker.io/library/{id}"));
    }

    #[test]
    fn pull_frames_are_not_success_until_terminal() {
        let mut p = Progress::default();
        for n in [1, 3, 2] {
            p.event(
                &serde_json::to_vec(
                    &json!({"status":"Downloading","id":"abc","progressDetail":{"current":n}}),
                )
                .unwrap(),
                true,
            )
            .unwrap();
        }
        assert_eq!(p.bytes, 3);
        assert!(!p.complete);
        p.event(
            br#"{"status":"Status: Downloaded newer image for org/app:v1"}"#,
            true,
        )
        .unwrap();
        assert!(p.complete);
    }
}
