use gsm_plugin_sdk::PluginConfig;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// 插件私有状态目录名，位于 `GSM_NODE_STATE_DIRECTORY` 之下。
pub(crate) const DATA_DIRECTORY: &str = "minecraft-deployment-data";

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct Config {
    /// 可选的既有 Java 可执行文件绝对路径；不配置时自动准备 Temurin JRE。
    #[serde(default)]
    pub(crate) java_path: Option<PathBuf>,
    #[serde(default = "default_cache_minutes")]
    pub(crate) catalog_cache_minutes: u64,
    #[serde(default = "default_installer_timeout_minutes")]
    pub(crate) installer_timeout_minutes: u64,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            java_path: None,
            catalog_cache_minutes: default_cache_minutes(),
            installer_timeout_minutes: default_installer_timeout_minutes(),
        }
    }
}

fn default_cache_minutes() -> u64 {
    10
}

fn default_installer_timeout_minutes() -> u64 {
    30
}

impl Config {
    pub(crate) fn catalog_cache_seconds(&self) -> u64 {
        self.catalog_cache_minutes * 60
    }

    pub(crate) fn validate(&self) -> anyhow::Result<()> {
        if let Some(path) = &self.java_path {
            anyhow::ensure!(
                path.is_absolute() && path.file_name().is_some(),
                "javaPath 必须是包含可执行文件名和文件名的绝对路径"
            );
            anyhow::ensure!(
                std::fs::metadata(path).is_ok_and(|meta| meta.is_file()),
                "javaPath 指向的文件不存在或不是普通文件"
            );
        }
        anyhow::ensure!(
            (1..=1440).contains(&self.catalog_cache_minutes),
            "catalogCacheMinutes 必须在 1 到 1440 之间"
        );
        anyhow::ensure!(
            (1..=240).contains(&self.installer_timeout_minutes),
            "installerTimeoutMinutes 必须在 1 到 240 之间"
        );
        Ok(())
    }
}

pub(crate) fn handle() -> PluginConfig<Config> {
    PluginConfig::new(Config::default())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_are_usable_and_out_of_range_values_are_rejected() {
        let mut config = Config::default();
        assert!(config.validate().is_ok());
        config.catalog_cache_minutes = 0;
        assert!(config.validate().is_err());
        config.catalog_cache_minutes = 10;
        config.installer_timeout_minutes = 0;
        assert!(config.validate().is_err());
        config.installer_timeout_minutes = 30;
        config.java_path = Some(PathBuf::from("java"));
        assert!(config.validate().is_err());
        config.java_path = Some(PathBuf::from(if cfg!(windows) {
            r"C:\不存在\java.exe"
        } else {
            "/不存在/java"
        }));
        assert!(config.validate().is_err());
    }
}
