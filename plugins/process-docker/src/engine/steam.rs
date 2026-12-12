use super::{Created, Engine, EngineError, Result, is_full_id, query_value};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, path::Path};

pub(crate) const IMAGE: &str = "docker.io/xiaozhu674/game_container:steam-games-latest";

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct ImageInspect {
    #[serde(rename = "Id")]
    id: String,
    os: String,
    architecture: String,
}

impl Engine {
    pub(crate) async fn steam_image(&self) -> Result<Option<String>> {
        let images = self.images().await?;
        let mut matches = images
            .iter()
            .filter(|im| im.repo_tags.iter().any(|tag| image_tag_matches(tag)));
        let Some(image) = matches.next() else {
            return Ok(None);
        };
        if matches.any(|other| other.id != image.id) {
            return Err(EngineError::Protocol(
                "Steam 镜像标签对应多个本地镜像 ID".into(),
            ));
        }
        let inspect: ImageInspect = self
            .get(&self.path(&format!("/images/{}/json", query_value(&image.id)))?)
            .await?
            .decode()?;
        if inspect.id != image.id {
            return Err(EngineError::Protocol(
                "Steam 镜像检查回执 ID 与本地列表不一致".into(),
            ));
        }
        if inspect.os != "linux" || inspect.architecture != "amd64" {
            return Err(EngineError::Protocol(
                "本地 Steam 镜像不是 linux/amd64；请提供匹配镜像".into(),
            ));
        }
        Ok(Some(image.id.clone()))
    }

    pub(crate) async fn create_steam(
        &self,
        name: &str,
        options: &Container<'_>,
    ) -> Result<Created> {
        self.create_request(name, &options.request()?).await
    }
}

fn image_tag_matches(tag: &str) -> bool {
    tag == IMAGE || IMAGE.strip_prefix("docker.io/") == Some(tag)
}

pub(crate) struct Container<'a> {
    pub(crate) image: &'a str,
    pub(crate) runtime: &'a Path,
    pub(crate) work_dir: Option<&'a Path>,
    pub(crate) command_args: &'a [String],
    pub(crate) labels: &'a BTreeMap<String, String>,
    pub(crate) interactive: bool,
    pub(crate) uid: u32,
    pub(crate) gid: u32,
}

impl Container<'_> {
    fn request(&self) -> Result<ContainerRequest<'_>> {
        if !self.image.strip_prefix("sha256:").is_some_and(is_full_id) {
            return Err(EngineError::Invalid(
                "Steam helper 只接受已核对的完整镜像 ID".into(),
            ));
        }
        let mut mounts = vec![mount(self.runtime, "/var/lib/gsm-steam")?];
        if let Some(work_dir) = self.work_dir {
            mounts.push(mount(work_dir, "/data")?);
        }
        // Shell 仅部署固定的镜像引导脚本，Steam 参数通过独立的 argv 槽传递。
        let mut cmd = vec!["-c".into(), ENTRY.into(), "gsm-steam".into()];
        cmd.extend_from_slice(self.command_args);
        Ok(ContainerRequest {
            image: self.image,
            entrypoint: ["/bin/sh"],
            cmd,
            user: format!("{}:{}", self.uid, self.gid),
            env: ["HOME=/var/lib/gsm-steam", "USER=gsm-steam", "LANG=C.UTF-8"],
            working_dir: "/var/lib/gsm-steam",
            tty: true,
            open_stdin: self.interactive,
            stdin_once: self.interactive,
            labels: self.labels,
            host_config: HostConfig {
                auto_remove: false,
                log_config: LogConfig { kind: "none" },
                mounts,
            },
        })
    }
}

const ENTRY: &str = r#"set -eu
umask 077
root=/var/lib/gsm-steam
if [ ! -f "$root/steamcmd/steamcmd.sh" ]; then
    stage=$(mktemp -d "$root/.seed.XXXXXXXX")
    trap 'rm -rf -- "$stage"' EXIT
    cp -R -- /opt/steamcmd/. "$stage/"
    chmod -R u+rwX -- "$stage"
    mv -T -- "$stage" "$root/steamcmd"
    trap - EXIT
fi
cd "$root/steamcmd"
exec ./steamcmd.sh "$@""#;

fn mount<'a>(source: &'a Path, target: &'static str) -> Result<Mount<'a>> {
    let source = source
        .to_str()
        .filter(|value| Path::new(value).is_absolute() && !value.chars().any(char::is_control))
        .ok_or_else(|| {
            EngineError::Invalid("Steam helper 挂载目录不是有效的宿主绝对路径".into())
        })?;
    Ok(Mount {
        kind: "bind",
        source,
        target,
    })
}

#[derive(Serialize)]
#[serde(rename_all = "PascalCase")]
struct ContainerRequest<'a> {
    image: &'a str,
    entrypoint: [&'static str; 1],
    cmd: Vec<String>,
    user: String,
    env: [&'static str; 3],
    working_dir: &'static str,
    tty: bool,
    open_stdin: bool,
    stdin_once: bool,
    labels: &'a BTreeMap<String, String>,
    host_config: HostConfig<'a>,
}

#[derive(Serialize)]
#[serde(rename_all = "PascalCase")]
struct HostConfig<'a> {
    auto_remove: bool,
    log_config: LogConfig,
    mounts: Vec<Mount<'a>>,
}

#[derive(Serialize)]
struct LogConfig {
    #[serde(rename = "Type")]
    kind: &'static str,
}

#[derive(Serialize)]
#[serde(rename_all = "PascalCase")]
struct Mount<'a> {
    #[serde(rename = "Type")]
    kind: &'static str,
    source: &'a str,
    target: &'static str,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn preflight_accepts_only_the_exact_local_image_tag() {
        for tag in [IMAGE, "xiaozhu674/game_container:steam-games-latest"] {
            assert!(image_tag_matches(tag));
        }
        for tag in [
            "not-docker.io/xiaozhu674/game_container:steam-games-latest",
            "xiaozhu674/game_container:latest",
            "xiaozhu674/game_container:steam-games-latest-copy",
        ] {
            assert!(!image_tag_matches(tag));
        }
    }

    #[test]
    fn helper_has_no_docker_log_and_does_not_mount_the_game_itself_into_its_cache() {
        let image = format!("sha256:{}", "a".repeat(64));
        let args = vec!["+login".into(), "anonymous".into(), "+quit".into()];
        let labels = BTreeMap::new();
        let config = Container {
            image: &image,
            runtime: Path::new("/private/cache"),
            work_dir: Some(Path::new("/srv/game one")),
            command_args: &args,
            labels: &labels,
            interactive: false,
            uid: 123,
            gid: 456,
        };
        let wire = serde_json::to_value(config.request().unwrap()).unwrap();
        assert_eq!(
            wire["Cmd"].as_array().unwrap()[3..],
            *json!(["+login", "anonymous", "+quit"]).as_array().unwrap()
        );
        assert_eq!(wire["Image"], image);
        assert_eq!(wire["User"], "123:456");
        assert_eq!(wire["OpenStdin"], false);
        assert_eq!(wire["HostConfig"]["AutoRemove"], false);
        assert_eq!(wire["HostConfig"]["LogConfig"]["Type"], "none");
        assert_eq!(
            wire["HostConfig"]["Mounts"][0]["Target"],
            "/var/lib/gsm-steam"
        );
        assert_eq!(wire["HostConfig"]["Mounts"][1]["Target"], "/data");
    }
}
