use super::{Created, Engine, EngineError, Result, is_full_id, query_value};
use crate::model::{Config, Fault};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, path::Path};

pub(crate) const IMAGE: &str = "docker.io/xiaozhu674/game_container:steam-games-latest";

pub(crate) fn touches_data(value: &str) -> bool {
    let path = Path::new(value);
    path.starts_with("/data")
        || Path::new("/data").starts_with(path)
        || path
            .components()
            .any(|c| c == std::path::Component::ParentDir)
}

/// 镜像的降权启动器要求 /data 是挂载点；只给该启动形状补容器内空父目录。
pub(crate) fn needs_data_parent(config: &Config) -> bool {
    let mut data = config.mounts.iter().filter(|m| touches_data(&m.target));
    config.image == IMAGE
        && config.args.len() > 1
        && config.args[0] == "/usr/local/bin/gsm-run-game"
        && config.working_dir.as_deref() == Some("/data/server")
        && data
            .next()
            .is_some_and(|m| m.target == "/data/server" && !m.read_only)
        && data.next().is_none()
}

impl super::ContainerInspect {
    pub(crate) fn steam_root_source(&self, parent: bool) -> std::result::Result<&str, Fault> {
        let mut source = None;
        let mut need_parent = parent;
        for m in self
            .mounts
            .as_deref()
            .unwrap_or_default()
            .iter()
            .filter(|m| touches_data(&m.destination))
        {
            if need_parent
                && m.kind == "tmpfs"
                && m.destination == "/data"
                && m.source.as_deref().is_none_or(str::is_empty)
            {
                need_parent = false;
            } else if source.is_none()
                && m.kind == "bind"
                && m.destination == "/data/server"
                && m.writable == Some(true)
                && m.source.is_some()
            {
                source = m.source.as_deref();
            } else {
                return Err(Fault::unavailable(
                    "Steam 容器数据挂载被覆盖或不可写，请核对原实例",
                ));
            }
        }
        source.filter(|_| !need_parent).ok_or_else(|| {
            Fault::unavailable(
                "未确认 Steam 容器的 /data/server 绑定或降权启动器所需的临时父挂载，请核对原实例",
            )
        })
    }
}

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
    pub(crate) disable_self_update: bool,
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
        let entry = format!("disabled={}\n{ENTRY}", u8::from(self.disable_self_update));
        let mut cmd = vec!["-c".into(), entry, "gsm-steam".into()];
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
[ ! -L "$root/steamcmd" ] || exit 118
if [ ! -f "$root/steamcmd/steamcmd.sh" ]; then
    stage=$(mktemp -d "$root/.seed.XXXXXXXX")
    trap 'rm -rf -- "$stage"' EXIT
    cp -R -- /opt/steamcmd/. "$stage/"
    chmod -R u+rwX -- "$stage"
    mv -T -- "$stage" "$root/steamcmd"
    trap - EXIT
fi
cd "$root/steamcmd"
owner=.gsm-steam.cfg
cfg=steam.cfg
policy() { printf '%s\n' 'BootStrapperInhibitAll=enable' 'BootStrapperForceSelfUpdate=disable'; }
if [ -e "$owner" ] || [ -L "$owner" ]; then
    [ -f "$owner" ] && [ ! -L "$owner" ] && policy | cmp -s - "$owner" || exit 118
    if [ -e "$cfg" ] || [ -L "$cfg" ]; then
        [ ! -L "$cfg" ] && [ "$cfg" -ef "$owner" ] || exit 118
    fi
elif [ "$disabled" = 1 ]; then
    [ ! -e "$cfg" ] && [ ! -L "$cfg" ] || exit 118
    tmp=$(mktemp .gsm-policy.XXXXXXXX) || exit 118
    trap 'rm -f -- "$tmp"' EXIT
    policy > "$tmp" || exit 118
    ln -T -- "$tmp" "$owner" || exit 118
    rm -- "$tmp"
    trap - EXIT
fi
if [ "$disabled" = 1 ]; then
    [ -e "$cfg" ] || ln -T -- "$owner" "$cfg" || exit 118
    [ ! -L "$cfg" ] && [ "$cfg" -ef "$owner" ] && policy | cmp -s - "$cfg" || exit 118
elif [ -f "$owner" ]; then
    rm -f -- "$cfg" "$owner" || exit 118
fi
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
    fn helper_updates_only_owned_root_config() {
        use std::{fs, os::unix::fs::PermissionsExt, process::Command};
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path();
        for dir in ["source/linux32", "runtime", "game"] {
            fs::create_dir_all(home.join(dir)).unwrap();
        }
        let fake = home.join("source/steamcmd.sh");
        fs::write(&fake, b"#!/bin/sh\nexit 0\n").unwrap();
        fs::set_permissions(&fake, fs::Permissions::from_mode(0o755)).unwrap();
        let script = ENTRY
            .replace("/var/lib/gsm-steam", "runtime")
            .replace("/opt/steamcmd", "source");
        let run = |value| {
            Command::new("/bin/sh")
                .arg("-c")
                .arg(&script)
                .env("disabled", value)
                .current_dir(home)
                .status()
                .unwrap()
                .code()
        };
        let cfg = home.join("runtime/steamcmd/steam.cfg");
        let expected = b"BootStrapperInhibitAll=enable\nBootStrapperForceSelfUpdate=disable\n";
        assert_eq!(run("1"), Some(0));
        assert_eq!(run("1"), Some(0));
        assert_eq!(fs::read(&cfg).unwrap(), expected);
        assert!(!home.join("runtime/steamcmd/linux32/steam.cfg").exists());
        assert!(!home.join("source/steam.cfg").exists());
        assert!(!home.join("game/steam.cfg").exists());
        assert_eq!(run("0"), Some(0));
        assert!(!cfg.exists());
        fs::write(&cfg, expected).unwrap();
        assert_eq!(run("1"), Some(118));
        assert_eq!(run("0"), Some(0));
        assert_eq!(fs::read(&cfg).unwrap(), expected);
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
            disable_self_update: true,
            labels: &labels,
            interactive: false,
            uid: 123,
            gid: 456,
        };
        let wire = serde_json::to_value(config.request().unwrap()).unwrap();
        assert!(wire["Cmd"][1].as_str().unwrap().starts_with("disabled=1\n"));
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
