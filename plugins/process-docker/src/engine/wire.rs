use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

#[derive(Debug, Deserialize)]
pub(super) struct VersionReply {
    #[serde(rename = "Version")]
    pub(super) version: String,
    #[serde(rename = "ApiVersion")]
    pub(super) api_version: String,
    #[serde(rename = "MinAPIVersion")]
    pub(super) min_api_version: String,
    #[serde(rename = "Os")]
    pub(super) os: String,
}

#[derive(Debug, Deserialize)]
pub(super) struct InfoReply {
    #[serde(rename = "ID")]
    pub(super) id: String,
    #[serde(rename = "OSType")]
    pub(super) os_type: String,
    #[serde(rename = "ServerVersion")]
    pub(super) server_version: String,
}

fn null_to_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de> + Default,
{
    Ok(Option::<T>::deserialize(deserializer)?.unwrap_or_default())
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub(crate) struct ImageSummary {
    pub(crate) id: String,
    #[serde(deserialize_with = "null_to_default")]
    pub(crate) repo_tags: Vec<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub(super) struct ContainerListEntry {
    pub(super) id: String,
    #[serde(deserialize_with = "null_to_default")]
    pub(super) labels: BTreeMap<String, String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub(super) struct Created {
    pub(super) id: String,
}

#[derive(Clone, Debug)]
pub(crate) struct ContainerInspect {
    pub(crate) id: String,
    pub(crate) image: String,
    pub(crate) labels: BTreeMap<String, String>,
    pub(crate) tty: bool,
    pub(crate) open_stdin: bool,
    pub(crate) stdin_once: bool,
    pub(crate) auto_remove: bool,
    pub(crate) state: ContainerState,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub(crate) struct ContainerState {
    pub(crate) status: String,
    pub(crate) running: bool,
    pub(crate) restarting: bool,
    pub(crate) paused: bool,
    pub(crate) dead: bool,
    #[serde(rename = "OOMKilled")]
    pub(crate) oom_killed: bool,
    pub(crate) started_at: String,
    pub(crate) finished_at: String,
    pub(crate) error: String,
    pub(crate) exit_code: i64,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub(super) struct InspectReply {
    pub(super) id: String,
    image: String,
    config: InspectConfig,
    host_config: InspectHostConfig,
    state: ContainerState,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct InspectConfig {
    #[serde(deserialize_with = "null_to_default")]
    labels: BTreeMap<String, String>,
    tty: bool,
    open_stdin: bool,
    stdin_once: bool,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct InspectHostConfig {
    auto_remove: bool,
}

impl From<InspectReply> for ContainerInspect {
    fn from(wire: InspectReply) -> Self {
        Self {
            id: wire.id,
            image: wire.image,
            labels: wire.config.labels,
            tty: wire.config.tty,
            open_stdin: wire.config.open_stdin,
            stdin_once: wire.config.stdin_once,
            auto_remove: wire.host_config.auto_remove,
            state: wire.state,
        }
    }
}

#[derive(Clone, Debug, Default)]
pub(crate) struct CreateConfig {
    pub(crate) image: String,
    pub(crate) cmd: Vec<String>,
    pub(crate) labels: BTreeMap<String, String>,
    pub(crate) host_config: CreateHostConfig,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct CreateHostConfig {
    pub(crate) port_bindings: BTreeMap<String, Vec<PortBinding>>,
    pub(crate) mounts: Vec<BindMount>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "PascalCase")]
pub(crate) struct PortBinding {
    #[serde(rename = "HostIp")]
    pub(crate) host_ip: String,
    pub(crate) host_port: String,
}

#[derive(Clone, Debug)]
pub(crate) struct BindMount {
    pub(crate) source: String,
    pub(crate) target: String,
    pub(crate) read_only: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "PascalCase")]
pub(super) struct CreateRequest<'a> {
    image: &'a str,
    cmd: &'a [String],
    tty: bool,
    open_stdin: bool,
    stdin_once: bool,
    labels: &'a BTreeMap<String, String>,
    exposed_ports: BTreeMap<&'a str, Empty>,
    host_config: HostConfig<'a>,
}

#[derive(Serialize)]
struct Empty {}

#[derive(Serialize)]
#[serde(rename_all = "PascalCase")]
struct HostConfig<'a> {
    auto_remove: bool,
    port_bindings: &'a BTreeMap<String, Vec<PortBinding>>,
    mounts: Vec<Mount<'a>>,
}

#[derive(Serialize)]
#[serde(rename_all = "PascalCase")]
struct Mount<'a> {
    #[serde(rename = "Type")]
    kind: &'static str,
    source: &'a str,
    target: &'a str,
    read_only: bool,
}

impl<'a> From<&'a CreateConfig> for CreateRequest<'a> {
    fn from(config: &'a CreateConfig) -> Self {
        Self {
            image: &config.image,
            cmd: &config.cmd,
            tty: true,
            open_stdin: true,
            stdin_once: false,
            labels: &config.labels,
            exposed_ports: config
                .host_config
                .port_bindings
                .keys()
                .map(|key| (key.as_str(), Empty {}))
                .collect(),
            host_config: HostConfig {
                auto_remove: false,
                port_bindings: &config.host_config.port_bindings,
                mounts: config
                    .host_config
                    .mounts
                    .iter()
                    .map(|mount| Mount {
                        kind: "bind",
                        source: &mount.source,
                        target: &mount.target,
                        read_only: mount.read_only,
                    })
                    .collect(),
            },
        }
    }
}
