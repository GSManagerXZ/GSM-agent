//! 镜像引用和 Engine 回执的纯校验；不使用 Panel 目录作为允许列表。
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{fs::File, io, path::Path};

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
    if !reply["RepoTags"].as_array().is_some_and(|tags| {
        tags.iter()
            .filter_map(Value::as_str)
            .any(|s| canonical(s) == canonical(reference))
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
                .is_some_and(|(r, d)| canonical(r) == canonical(repo) && digest(d))
        })
        .collect();
    Ok(json!({"reference":reference,"id":id,"platform":"linux/amd64","digests":digests}))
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
