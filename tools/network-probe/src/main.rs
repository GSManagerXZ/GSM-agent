mod actions;

use anyhow::{Result, ensure};
use gsm_network_probe::PLUGIN_ID;
use gsm_plugin_sdk::{Hooks, PluginConfig, serve_with_tasks};
use serde::{Deserialize, Serialize};
use std::{net::SocketAddr, path::PathBuf};

#[derive(Clone, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields, rename_all = "camelCase")]
pub(crate) struct Config {
    fixture_address: SocketAddr,
    dataset_directory: Option<PathBuf>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            fixture_address: SocketAddr::from(([127, 0, 0, 1], 38761)),
            dataset_directory: None,
        }
    }
}

impl Config {
    fn validate(&self) -> Result<()> {
        ensure!(self.fixture_address.ip().is_loopback() && self.fixture_address.port() != 0);
        if let Some(directory) = &self.dataset_directory {
            ensure!(directory.is_absolute() && directory.is_dir());
        }
        Ok(())
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let config = PluginConfig::new(Config::default());
    let calls = config.clone();
    serve_with_tasks(
        PLUGIN_ID,
        env!("CARGO_PKG_VERSION"),
        actions::catalog(),
        vec![actions::DOWNLOAD.into(), actions::UPLOAD.into()],
        move |call, context| actions::dispatch(call, context, calls.current()),
        Hooks::default()
            .with_bridge_imports(vec![gsm_network_sdk::import()])
            .with_config(config, Config::validate),
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_configured_loopback_ip_and_nonzero_port_are_accepted() {
        let accepted = Config::default();
        assert!(accepted.validate().is_ok());
        for addr in ["127.0.0.1:0", "192.0.2.1:1234", "0.0.0.0:1234"] {
            let rejected = Config {
                fixture_address: addr.parse().unwrap(),
                ..Config::default()
            };
            assert!(rejected.validate().is_err());
        }
    }
}
