use crate::service::{Result, unavailable};
use crate::storage::Storage;
use gsm_plugin_sdk::{CallError, PluginConfig};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    path::PathBuf,
    sync::atomic::{AtomicBool, Ordering},
};

// 只有缺键才允许沿用旧值；null 不能变成一次意外的回退。
fn present<'de, D: Deserializer<'de>, T: Deserialize<'de>>(
    d: D,
) -> std::result::Result<Option<T>, D::Error> {
    T::deserialize(d).map(Some)
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) enum Runtime {
    #[default]
    #[serde(skip)]
    Default,
    #[cfg(target_os = "linux")]
    Native,
}

impl Runtime {
    pub(crate) fn is_default(&self) -> bool {
        *self == Self::Default
    }

    pub(crate) fn docker(self) -> bool {
        cfg!(target_os = "linux") && self.is_default()
    }
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct Environment {
    #[serde(default, skip_serializing_if = "Runtime::is_default")]
    pub(crate) runtime: Runtime,
    pub(crate) steamcmd_directory: Option<PathBuf>,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    expected_steamcmd_config_token: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(default, rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct Config {
    #[serde(deserialize_with = "present", skip_serializing_if = "Option::is_none")]
    pub(crate) steamcmd_directory: Option<PathBuf>,
    pub(crate) disable_steamcmd_self_update: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            steamcmd_directory: None,
            disable_steamcmd_self_update: true,
        }
    }
}

impl Config {
    pub(crate) fn validate(&self) -> anyhow::Result<()> {
        if let Some(path) = &self.steamcmd_directory {
            anyhow::ensure!(
                path.as_os_str().is_empty()
                    || (path.is_absolute()
                        && !path.to_string_lossy().chars().any(char::is_control)),
                "steamcmdDirectory 必须是节点上的绝对目录或空字符串"
            );
        }
        Ok(())
    }

    fn effective(&self, input: &Environment) -> Result<Self> {
        if cfg!(target_os = "linux") && input.steamcmd_directory.is_some() {
            return Err(CallError::invalid(
                "Linux 原生 SteamCMD 路径请在节点插件配置中设置，不能随请求覆盖",
            ));
        }
        Ok(Self {
            // Docker 保持原目录缺省值与令牌；Linux 原生即使没有来源也与 Docker 区分。
            steamcmd_directory: if input.runtime.docker() {
                None
            } else if cfg!(target_os = "linux") {
                // 仅缺键时使用镜像来源。显式空目录仍按原规则选择受管安装。
                Some(self.native_directory(
                    std::env::var("GSM_CONTAINER_ACTIVATION").as_deref() == Ok("1"),
                    std::env::var_os("GSM_CONTAINER_STEAMCMD_DIRECTORY").map(PathBuf::from),
                ))
            } else {
                self.steamcmd_directory
                    .clone()
                    .or_else(|| input.steamcmd_directory.clone())
            },
            disable_steamcmd_self_update: self.disable_steamcmd_self_update,
        })
    }

    fn native_directory(&self, container: bool, image: Option<PathBuf>) -> PathBuf {
        self.steamcmd_directory
            .clone()
            .or(image.filter(|_| container))
            .unwrap_or_default()
    }

    fn select_managed(&mut self, storage: &Storage) -> Result<bool> {
        if crate::host::missing(self.steamcmd_directory.as_deref())
            && let Some(path) = storage.published().map_err(|e| {
                unavailable(format!(
                    "[STEAM_INSTALL_SOURCE] 核对受管 SteamCMD 失败：{e}；请检查状态目录后重试"
                ))
            })?
        {
            self.steamcmd_directory = Some(path);
            return Ok(true);
        }
        Ok(false)
    }

    fn token(&self) -> String {
        let mut hash = Sha256::new();
        hash.update(std::env::consts::OS);
        hash.update([
            self.disable_steamcmd_self_update as u8,
            self.steamcmd_directory.is_some() as u8,
        ]);
        if let Some(path) = &self.steamcmd_directory {
            hash.update(path.as_os_str().as_encoded_bytes());
        }
        format!("{:x}", hash.finalize())
    }

    pub(crate) fn report(&self) -> Value {
        let mut value = json!(self);
        value["steamcmdConfigToken"] = json!(self.token());
        value["platform"] = json!(std::env::consts::OS);
        value["ready"] = json!(false);
        value["probeRequired"] = json!(false);
        value
    }
}

fn changed() -> CallError {
    unavailable("[STEAM_CONFIG_CHANGED] 节点 SteamCMD 配置已变化，未启动；请重新预检后再提交")
}

// 每个任务独享。首次启动后，认证和缓存核实、重装探测和下载等阶段沿用同一设置。
pub(crate) struct Snapshot {
    pub(crate) settings: Config,
    pub(crate) managed: bool,
    storage: Storage,
    source: PluginConfig<Config>,
    input: Environment,
    started: AtomicBool,
}

impl Snapshot {
    pub(crate) fn runtime(&self) -> Runtime {
        self.input.runtime
    }

    pub(crate) fn new(
        source: &PluginConfig<Config>,
        input: Environment,
        storage: &Storage,
    ) -> Result<Self> {
        Self::capture(source, input, storage, false)
    }

    pub(crate) fn capture(
        source: &PluginConfig<Config>,
        input: Environment,
        storage: &Storage,
        install: bool,
    ) -> Result<Self> {
        let settings = source.current().effective(&input)?;
        let (settings, managed, reuse_token) = {
            let mut resolved = settings.clone();
            let managed = !input.runtime.docker() && resolved.select_managed(storage)?;
            // 两个安装任务可持同一缺失预检令牌排队。仅安装可核对发布前令牌；
            // 其他任务必须重新预检，不能在来源改变后沿用旧令牌启动。
            let reuse = install
                && managed
                && input.expected_steamcmd_config_token.as_ref() == Some(&settings.token());
            (resolved, managed, reuse)
        };
        if input
            .expected_steamcmd_config_token
            .as_ref()
            .is_some_and(|token| !reuse_token && *token != settings.token())
        {
            return Err(changed());
        }
        Ok(Self {
            settings,
            managed,
            storage: storage.clone(),
            source: source.clone(),
            input,
            started: AtomicBool::new(false),
        })
    }

    pub(crate) fn begin(&self) -> Result<()> {
        if !self.started.load(Ordering::Relaxed) {
            self.check_current()?;
            self.started.store(true, Ordering::Relaxed);
        }
        Ok(())
    }

    pub(crate) fn check_current(&self) -> Result<()> {
        let mut current = self.source.current().effective(&self.input)?;
        if !self.runtime().docker() {
            current.select_managed(&self.storage)?;
        }
        if current.token() != self.settings.token() {
            return Err(changed());
        }
        Ok(())
    }

    pub(crate) fn require_helper(&self, reply: &gsm_plugin_sdk::Object) -> Result<()> {
        if self.settings.disable_steamcmd_self_update
            && reply.get("disableSteamcmdSelfUpdate") != Some(&Value::Bool(true))
        {
            return Err(unavailable(
                "[STEAM_SELF_UPDATE_UNSUPPORTED] Docker helper 不支持禁用 SteamCMD 自更新；请升级 process.docker 至 0.2.20 或更高版本后重试",
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gsm_plugin_sdk::{CallCode, Object};

    #[test]
    fn container_seed_is_only_the_unconfigured_native_default() {
        let mut config = Config::default();
        let image = Some(PathBuf::from("image"));
        assert_eq!(
            config.native_directory(true, image.clone()),
            PathBuf::from("image")
        );
        assert_eq!(
            config.native_directory(false, image.clone()),
            PathBuf::new()
        );
        for selected in [PathBuf::new(), PathBuf::from("manual")] {
            config.steamcmd_directory = Some(selected.clone());
            assert_eq!(config.native_directory(true, image.clone()), selected);
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn native_and_docker_never_share_tool_or_token() {
        let root = tempfile::tempdir().unwrap();
        let state = root.path().join("state");
        crate::storage::private_dir(&state).unwrap();
        let storage = Storage::open(&state).unwrap();
        let native: Environment = serde_json::from_value(json!({"runtime":"native"})).unwrap();
        let manual = root.path().join("manual");
        let config = Config {
            steamcmd_directory: Some(manual.clone()),
            ..Default::default()
        };
        config.validate().unwrap();
        assert!(
            Config {
                steamcmd_directory: Some("relative".into()),
                ..Default::default()
            }
            .validate()
            .is_err()
        );
        let source = PluginConfig::new(config);
        let before = Snapshot::new(&source, native.clone(), &storage)
            .ok()
            .unwrap();
        assert!(!before.managed);
        let docker = Snapshot::new(&source, Environment::default(), &storage)
            .ok()
            .unwrap();
        assert!(docker.settings.steamcmd_directory.is_none());
        assert_ne!(before.settings.token(), docker.settings.token());
        let path = storage.managed_path();
        crate::storage::private_dir(&path).unwrap();
        std::fs::create_dir(path.join("linux32")).unwrap();
        for file in [
            crate::host::ENTRY,
            crate::host::LIBRARY,
            "linux32/steamcmd",
            "linux-probe.txt",
        ] {
            std::fs::write(path.join(file), b"fixture").unwrap();
        }
        let managed = Snapshot::new(&source, native.clone(), &storage)
            .ok()
            .unwrap();
        assert!(managed.managed && managed.settings.steamcmd_directory == Some(path));
        assert!(before.begin().is_err());
        assert!(docker.begin().is_ok());
        std::fs::create_dir(&manual).unwrap();
        std::fs::write(manual.join(crate::host::ENTRY), b"bad").unwrap();
        assert!(managed.begin().is_err());
        let manual_source = Snapshot::new(&source, native, &storage).ok().unwrap();
        assert!(
            !manual_source.managed && manual_source.settings.steamcmd_directory == Some(manual)
        );
    }

    #[test]
    fn legacy_and_current_helper_require_explicit_capability_only_when_enabled() {
        let state = tempfile::tempdir().unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(state.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        let storage = Storage::open(state.path()).unwrap();
        let cfg: Config = serde_json::from_str("{}").unwrap();
        let enabled = PluginConfig::new(cfg);
        let disabled = PluginConfig::new(
            serde_json::from_value(json!({"disableSteamcmdSelfUpdate":false})).unwrap(),
        );
        let on = Snapshot::new(&enabled, Environment::default(), &storage)
            .ok()
            .unwrap();
        let off = Snapshot::new(&disabled, Environment::default(), &storage)
            .ok()
            .unwrap();
        assert!(on.settings.disable_steamcmd_self_update);
        assert!(!off.settings.disable_steamcmd_self_update);
        assert!(on.require_helper(&Object::new()).is_err());
        assert!(off.require_helper(&Object::new()).is_ok());
        for capability in [json!(true), json!("true"), json!(false), Value::Null] {
            let reply =
                Object::from_iter([("disableSteamcmdSelfUpdate".into(), capability.clone())]);
            assert_eq!(on.require_helper(&reply).is_ok(), capability == true);
        }
        let input: Environment =
            serde_json::from_value(json!({"expectedSteamcmdConfigToken": on.settings.token()}))
                .unwrap();
        assert!(Snapshot::new(&enabled, input.clone(), &storage).is_ok());
        assert!(
            matches!(Snapshot::new(&disabled,input,&storage),Err(e) if matches!(e.code,CallCode::Unavailable) && e.message.starts_with("[STEAM_CONFIG_CHANGED]"))
        );
        for invalid in [
            json!({"steamcmdDirectory":null}),
            json!({"disableSteamcmdSelfUpdate":null}),
            json!({"disableSteamcmdSelfUpdate":1}),
        ] {
            assert!(serde_json::from_value::<Config>(invalid).is_err());
        }
    }

    #[cfg(windows)]
    #[test]
    fn directory_uses_legacy_only_when_missing() {
        let request: Environment =
            serde_json::from_value(json!({"steamcmdDirectory":r"D:\old"})).unwrap();
        let default = Config::default();
        assert!(default.report().get("steamcmdDirectory").is_none());
        assert_eq!(
            default.effective(&request).ok().unwrap().report()["steamcmdDirectory"],
            r"D:\old"
        );
        for directory in ["", r"\\host\share\Steam", r"C:\Steam"] {
            let cfg: Config =
                serde_json::from_value(json!({"steamcmdDirectory":directory})).unwrap();
            assert!(cfg.validate().is_ok());
            let effective = cfg.effective(&request).ok().unwrap();
            assert_eq!(effective.report()["steamcmdDirectory"], directory);
            assert_ne!(effective.token(), default.token());
        }
        for directory in [r"C:Steam", r"\Steam", "relative", "C:\\bad\n"] {
            let cfg: Config =
                serde_json::from_value(json!({"steamcmdDirectory":directory})).unwrap();
            assert!(cfg.validate().is_err());
        }
    }
}
