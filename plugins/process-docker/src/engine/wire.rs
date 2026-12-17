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
    #[serde(flatten)]
    pub(super) resource_capabilities: ResourceCapabilities,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
pub(crate) struct ResourceCapabilities {
    #[serde(rename = "CPUSet", default)]
    pub(crate) cpu_set: bool,
    #[serde(rename = "CpuCfsPeriod", default)]
    pub(crate) cpu_period: bool,
    #[serde(rename = "CpuCfsQuota", default)]
    pub(crate) cpu_quota: bool,
    #[serde(rename = "MemoryLimit", default)]
    pub(crate) memory_limit: bool,
    #[serde(rename = "PidsLimit", default)]
    pub(crate) pids_limit: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "PascalCase")]
pub(crate) struct HostLimits {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) nano_cpus: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) memory: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) pids_limit: Option<i64>,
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

/// `GET /images/{id}/json` 里受管发布需要的字段：完整身份、平台和镜像默认配置。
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
    pub(crate) volumes: BTreeMap<String, serde_json::Value>,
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
pub(crate) struct Created {
    pub(crate) id: String,
    #[serde(default, deserialize_with = "present_warnings")]
    pub(crate) warnings: Option<Vec<String>>,
}

fn present_warnings<'de, D: serde::Deserializer<'de>>(
    de: D,
) -> Result<Option<Vec<String>>, D::Error> {
    null_to_default(de).map(Some)
}

#[derive(Clone, Debug)]
pub(crate) struct ContainerInspect {
    pub(crate) id: String,
    pub(crate) image: String,
    pub(crate) user: Option<String>,
    pub(crate) isolated: bool,
    pub(crate) labels: BTreeMap<String, String>,
    pub(crate) tty: bool,
    pub(crate) open_stdin: bool,
    pub(crate) stdin_once: bool,
    pub(crate) auto_remove: bool,
    pub(crate) cpuset_cpus: String,
    pub(crate) network_mode: String,
    pub(crate) limits: HostLimits,
    pub(crate) mounts: Option<Vec<InspectMount>>,
    pub(crate) state: ContainerState,
}

impl ContainerInspect {
    pub(crate) fn verify_placement(
        &self,
        config: &crate::model::Config,
    ) -> Result<(), crate::model::Fault> {
        use crate::model::{Fault, NetworkMode};
        let network_ok = match config.network_mode.unwrap_or_default() {
            NetworkMode::Bridge => matches!(self.network_mode.as_str(), "bridge" | "default"),
            NetworkMode::Host => self.network_mode == "host",
        };
        if !network_ok {
            return Err(Fault::unavailable(
                "Docker Inspect 未确认所需网络模式；未派发启动，请核对容器配置后重试",
            ));
        }
        if self.cpuset_cpus != config.cpuset() {
            return Err(Fault::unavailable(
                "Docker Inspect 的 CpusetCpus 与请求的 CPU 绑定不符；未派发启动，请核对容器配置后重试",
            ));
        }
        if super::steam::needs_data_parent(config) {
            let source = self.steam_root_source(true)?;
            if !config
                .mounts
                .iter()
                .any(|m| m.target == "/data/server" && m.source == source)
            {
                return Err(Fault::unavailable(
                    "Steam 容器绑定来源与实例目录不符；请核对原挂载后再启动",
                ));
            }
        }
        Ok(())
    }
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
    mounts: Option<Vec<InspectMount>>,
    state: ContainerState,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub(crate) struct InspectMount {
    #[serde(rename = "Type")]
    pub(crate) kind: String,
    pub(crate) source: Option<String>,
    pub(crate) destination: String,
    pub(crate) propagation: Option<String>,
    #[serde(rename = "RW", default)]
    pub(crate) writable: Option<bool>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct InspectConfig {
    user: Option<String>,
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
    privileged: Option<bool>,
    readonly_rootfs: Option<bool>,
    cap_add: Option<Vec<String>>,
    cap_drop: Option<Vec<String>>,
    security_opt: Option<Vec<String>>,
    #[serde(default)]
    cpuset_cpus: String,
    #[serde(default)]
    network_mode: String,
    #[serde(flatten)]
    limits: HostLimits,
}

impl From<InspectReply> for ContainerInspect {
    fn from(wire: InspectReply) -> Self {
        Self {
            id: wire.id,
            image: wire.image,
            user: wire.config.user,
            isolated: wire.host_config.privileged == Some(false)
                && wire.host_config.readonly_rootfs == Some(true)
                && wire.host_config.cap_add.is_none_or(|v| v.is_empty())
                && wire
                    .host_config
                    .cap_drop
                    .is_some_and(|v| v.iter().any(|c| c == "ALL"))
                && wire.host_config.security_opt.is_some_and(|v| {
                    v.iter().any(|s| {
                        matches!(s.as_str(), "no-new-privileges" | "no-new-privileges=true")
                    })
                }),
            labels: wire.config.labels,
            tty: wire.config.tty,
            open_stdin: wire.config.open_stdin,
            stdin_once: wire.config.stdin_once,
            auto_remove: wire.host_config.auto_remove,
            cpuset_cpus: wire.host_config.cpuset_cpus,
            network_mode: wire.host_config.network_mode,
            limits: wire.host_config.limits,
            mounts: wire.mounts,
            state: wire.state,
        }
    }
}

#[derive(Clone, Debug, Default)]
pub(crate) struct CreateConfig {
    pub(crate) image: String,
    pub(crate) cmd: Vec<String>,
    pub(crate) env: Vec<String>,
    pub(crate) working_dir: Option<String>,
    pub(crate) labels: BTreeMap<String, String>,
    pub(crate) host_config: CreateHostConfig,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct CreateHostConfig {
    pub(crate) network_mode: crate::model::NetworkMode,
    pub(crate) steam_data_parent: bool,
    pub(crate) cpuset_cpus: String,
    pub(crate) port_bindings: BTreeMap<String, Vec<PortBinding>>,
    pub(crate) mounts: Vec<BindMount>,
    pub(crate) limits: HostLimits,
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
    #[serde(skip_serializing_if = "<[String]>::is_empty")]
    env: &'a [String],
    #[serde(skip_serializing_if = "Option::is_none")]
    working_dir: Option<&'a str>,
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
    network_mode: crate::model::NetworkMode,
    #[serde(skip_serializing_if = "str::is_empty")]
    cpuset_cpus: &'a str,
    port_bindings: &'a BTreeMap<String, Vec<PortBinding>>,
    mounts: Vec<Mount<'a>>,
    #[serde(flatten)]
    limits: HostLimits,
}

#[derive(Serialize)]
#[serde(
    tag = "Type",
    rename_all = "lowercase",
    rename_all_fields = "PascalCase"
)]
enum Mount<'a> {
    Bind {
        source: &'a str,
        target: &'a str,
        read_only: bool,
    },
    Tmpfs {
        target: &'a str,
        tmpfs_options: TmpfsOptions,
    },
}

#[derive(Serialize)]
#[serde(rename_all = "PascalCase")]
struct TmpfsOptions {
    size_bytes: u64,
    mode: u32,
}

#[cfg(test)]
#[test]
fn steam_layout_only_wraps_the_exact_launcher_and_checks_both_mounts() {
    use super::steam::{IMAGE, needs_data_parent};
    use serde_json::json;
    let game = json!({"mode":"docker","image":IMAGE,"workingDir":"/data/server","args":["/usr/local/bin/gsm-run-game","./start"],"mounts":[{"source":"/games/fixture","target":"/data/server"}]});
    let config: crate::model::Config = serde_json::from_value(game.clone()).unwrap();
    assert!(needs_data_parent(&config));
    for (pointer, replacement) in [
        ("/image", json!("other")),
        ("/workingDir", json!("/data")),
        ("/args/0", json!("./other")),
        ("/mounts/0/target", json!("/data")),
    ] {
        let mut invalid = game.clone();
        *invalid.pointer_mut(pointer).unwrap() = replacement;
        assert!(!needs_data_parent(
            &serde_json::from_value(invalid).unwrap()
        ));
    }
    let mut readonly = config.clone();
    readonly.mounts[0].read_only = true;
    assert!(!needs_data_parent(&readonly));
    for target in [
        "/",
        "/data",
        "/data/server",
        "/data/server/sub",
        "/another/../data",
    ] {
        let mut nested = config.clone();
        nested
            .mounts
            .push(serde_json::from_value(json!({"source":"/other","target":target})).unwrap());
        assert!(!needs_data_parent(&nested));
    }
    let mut request = CreateConfig::default();
    request.host_config.steam_data_parent = true;
    request.host_config.mounts.push(BindMount {
        source: "/games/fixture".into(),
        target: "/data/server".into(),
        read_only: false,
    });
    let wire = serde_json::to_value(CreateRequest::from(&request)).unwrap();
    let mounts = &wire["HostConfig"]["Mounts"];
    assert_eq!(
        mounts[0],
        json!({"Type":"tmpfs","Target":"/data","TmpfsOptions":{"SizeBytes":1048576,"Mode":493}})
    );
    assert_eq!(
        mounts[1],
        json!({"Type":"bind","Target":"/data/server","Source":"/games/fixture","ReadOnly":false})
    );
    let parent = json!({"Type":"tmpfs","Destination":"/data","Source":""});
    let child =
        json!({"Type":"bind","Destination":"/data/server","Source":"/games/fixture","RW":true});
    let inspect:InspectReply=serde_json::from_value(json!({"Id":"fixture","Image":"local","Config":wire,"HostConfig":wire["HostConfig"],"Mounts":[child,parent],
        "State":{"Status":"created","Running":false,"Restarting":false,"Paused":false,"Dead":false,"OOMKilled":false,"StartedAt":"","FinishedAt":"","Error":"","ExitCode":0}})).unwrap();
    let mut seen = ContainerInspect::from(inspect);
    seen.verify_placement(&config).unwrap();
    for wrong in [
        json!([child]),
        json!([parent, child, child]),
        json!([parent,{"Type":"bind","Source":"/wrong","Destination":"/data/server","RW":true}]),
        json!([child,{"Type":"bind","Source":"/wrong","Destination":"/data"}]),
        json!([parent,{"Type":"bind","Source":"/games/fixture","Destination":"/data/server","RW":false}]),
    ] {
        seen.mounts = Some(serde_json::from_value(wrong).unwrap());
        assert!(seen.verify_placement(&config).is_err());
    }
}

#[cfg(test)]
#[test]
fn cpu_cores_create_and_inspect_verify_exact_placement() {
    use serde_json::json;
    let config: crate::model::Config = serde_json::from_value(
        json!({"mode":"docker","image":"local","networkMode":"host","cpuCores":[0,2,4]}),
    )
    .unwrap();
    let mut request = CreateConfig::default();
    request.host_config.network_mode = config.network_mode.unwrap();
    request.host_config.cpuset_cpus = config.cpuset();
    let wire = serde_json::to_value(CreateRequest::from(&request)).unwrap();
    assert_eq!(wire["HostConfig"]["NetworkMode"], "host");
    assert_eq!(wire["HostConfig"]["CpusetCpus"], "0,2,4");
    assert_eq!(wire["HostConfig"]["PortBindings"], json!({}));
    let capabilities: ResourceCapabilities =
        serde_json::from_value(json!({"CPUSet":true})).unwrap();
    assert!(capabilities.cpu_set);
    let inspect: InspectReply = serde_json::from_value(json!({"Id":"fixture","Image":"local","Config":wire,"HostConfig":wire["HostConfig"],
        "State":{"Status":"created","Running":false,"Restarting":false,"Paused":false,"Dead":false,"OOMKilled":false,"StartedAt":"","FinishedAt":"","Error":"","ExitCode":0}})).unwrap();
    let mut seen = ContainerInspect::from(inspect);
    seen.verify_placement(&config).unwrap();
    seen.network_mode = "bridge".into();
    assert!(seen.verify_placement(&config).is_err());
    seen.network_mode = "host".into();
    seen.cpuset_cpus.clear();
    assert!(seen.verify_placement(&config).is_err());
}

impl<'a> From<&'a CreateConfig> for CreateRequest<'a> {
    fn from(config: &'a CreateConfig) -> Self {
        Self {
            image: &config.image,
            cmd: &config.cmd,
            env: &config.env,
            working_dir: config.working_dir.as_deref(),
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
                network_mode: config.host_config.network_mode,
                cpuset_cpus: &config.host_config.cpuset_cpus,
                port_bindings: &config.host_config.port_bindings,
                mounts: config
                    .host_config
                    .steam_data_parent
                    .then_some(Mount::Tmpfs {
                        target: "/data",
                        tmpfs_options: TmpfsOptions {
                            size_bytes: 1024 * 1024,
                            mode: 0o755,
                        },
                    })
                    .into_iter()
                    .chain(config.host_config.mounts.iter().map(|mount| Mount::Bind {
                        source: &mount.source,
                        target: &mount.target,
                        read_only: mount.read_only,
                    }))
                    .collect(),
                limits: config.host_config.limits,
            },
        }
    }
}
