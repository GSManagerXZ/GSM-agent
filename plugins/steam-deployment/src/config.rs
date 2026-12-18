use crate::service::{Result, unavailable};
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

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct Environment {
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
                cfg!(windows),
                "Linux 的 SteamCMD 来自 Docker 镜像，请移除 steamcmdDirectory"
            );
            anyhow::ensure!(
                path.as_os_str().is_empty()
                    || (path.is_absolute()
                        && !path.to_string_lossy().chars().any(char::is_control)),
                "steamcmdDirectory 必须是 Windows 绝对目录或空字符串"
            );
        }
        Ok(())
    }

    fn effective(&self, input: &Environment) -> Result<Self> {
        if cfg!(target_os = "linux") && input.steamcmd_directory.is_some() {
            return Err(CallError::invalid("Linux 节点不使用 Windows SteamCMD 目录"));
        }
        Ok(Self {
            steamcmd_directory: self
                .steamcmd_directory
                .clone()
                .or_else(|| input.steamcmd_directory.clone()),
            disable_steamcmd_self_update: self.disable_steamcmd_self_update,
        })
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
    source: PluginConfig<Config>,
    input: Environment,
    started: AtomicBool,
}

impl Snapshot {
    pub(crate) fn new(source: &PluginConfig<Config>, input: Environment) -> Result<Self> {
        let settings = source.current().effective(&input)?;
        if input
            .expected_steamcmd_config_token
            .as_ref()
            .is_some_and(|token| *token != settings.token())
        {
            return Err(changed());
        }
        Ok(Self {
            settings,
            source: source.clone(),
            input,
            started: AtomicBool::new(false),
        })
    }

    pub(crate) fn begin(&self) -> Result<()> {
        if !self.started.load(Ordering::Relaxed) {
            if self.source.current().effective(&self.input)?.token() != self.settings.token() {
                return Err(changed());
            }
            self.started.store(true, Ordering::Relaxed);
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
    fn legacy_and_current_helper_require_explicit_capability_only_when_enabled() {
        let cfg: Config = serde_json::from_str("{}").unwrap();
        let enabled = PluginConfig::new(cfg);
        let disabled = PluginConfig::new(
            serde_json::from_value(json!({"disableSteamcmdSelfUpdate":false})).unwrap(),
        );
        let on = Snapshot::new(&enabled, Environment::default())
            .ok()
            .unwrap();
        let off = Snapshot::new(&disabled, Environment::default())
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
        assert!(Snapshot::new(&enabled, input.clone()).is_ok());
        assert!(
            matches!(Snapshot::new(&disabled,input),Err(e) if matches!(e.code,CallCode::Unavailable) && e.message.starts_with("[STEAM_CONFIG_CHANGED]"))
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
