use gsm_plugin_sdk::{CallCode, CallError, StreamCode, StreamError, resource::ResourceLimits};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::BTreeMap,
    net::IpAddr,
    path::{Path, PathBuf},
};
use uuid::Uuid;

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Settings {
    pub socket_path: PathBuf,
}
impl Default for Settings {
    fn default() -> Self {
        Self {
            socket_path: "/var/run/docker.sock".into(),
        }
    }
}
impl Settings {
    pub fn validate(&self) -> anyhow::Result<()> {
        anyhow::ensure!(
            clean_absolute(&self.socket_path) && self.socket_path.file_name().is_some(),
            "Engine socketPath 必须是绝对 Unix 文件路径"
        );
        Ok(())
    }
}

fn clean_absolute(path: &Path) -> bool {
    path.is_absolute() && !path.as_os_str().as_encoded_bytes().contains(&0)
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    Docker,
}

#[path = "../../instance_cpu.rs"]
pub mod cpu;

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum NetworkMode {
    #[default]
    Bridge,
    Host,
}

impl NetworkMode {
    fn decode<'de, D: serde::Deserializer<'de>>(de: D) -> Result<Option<Self>, D::Error> {
        Self::deserialize(de).map(Some)
    }
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Config {
    pub mode: Mode,
    pub image: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub ports: Vec<Port>,
    #[serde(default)]
    pub mounts: Vec<Mount>,
    #[serde(default, skip_serializing_if = "ResourceLimits::is_empty")]
    pub limits: ResourceLimits,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub working_dir: Option<String>,
    #[serde(
        default,
        deserialize_with = "cpu::decode",
        skip_serializing_if = "Option::is_none"
    )]
    pub cpu_cores: Option<Vec<u16>>,
    #[serde(
        default,
        deserialize_with = "NetworkMode::decode",
        skip_serializing_if = "Option::is_none"
    )]
    pub network_mode: Option<NetworkMode>,
}
impl Config {
    pub fn merge_placement(&mut self, previous: Option<&Self>) {
        self.cpu_cores = self
            .cpu_cores
            .take()
            .or_else(|| previous?.cpu_cores.clone())
            .filter(|cores| !cores.is_empty());
        // bridge 与旧默认完全等价；不改变旧摘要，也让显式回退后旧插件仍能读定义。
        self.network_mode = self
            .network_mode
            .or_else(|| previous?.network_mode)
            .filter(|mode| *mode != NetworkMode::Bridge);
    }

    pub fn cpuset(&self) -> String {
        self.cpu_cores
            .as_deref()
            .unwrap_or_default()
            .iter()
            .map(u16::to_string)
            .collect::<Vec<_>>()
            .join(",")
    }

    pub fn validate(&self) -> Result<(), Fault> {
        if self.image.trim().is_empty()
            || self.image.contains('\0')
            || self.args.iter().any(|v| v.contains('\0'))
        {
            return Err(Fault::invalid("镜像不能为空，镜像和参数不能包含空字符"));
        }
        if self.network_mode == Some(NetworkMode::Host) && !self.ports.is_empty() {
            return Err(Fault::invalid(
                "host 网络不支持端口映射，请清空端口映射或改用 bridge 后重试",
            ));
        }
        if self.ports.iter().any(|port| {
            port.host_port == 0
                || port.container_port == 0
                || port
                    .host_ip
                    .as_ref()
                    .is_some_and(|ip| ip.parse::<IpAddr>().is_err())
        }) {
            return Err(Fault::invalid(
                "端口必须在 1 到 65535 之间，hostIp 必须是 IP 地址",
            ));
        }
        if self.mounts.iter().any(|mount| {
            !clean_absolute(Path::new(&mount.source)) || !clean_absolute(Path::new(&mount.target))
        }) {
            return Err(Fault::invalid(
                "挂载源和目标须为绝对 Unix 路径，不能包含空字符",
            ));
        }
        if self
            .env
            .iter()
            .any(|(key, value)| key.is_empty() || key.contains(['=', '\0']) || value.contains('\0'))
        {
            return Err(Fault::invalid(
                "环境变量名不能为空或含等号，名称和值不能包含空字符",
            ));
        }
        if self
            .working_dir
            .as_ref()
            .is_some_and(|path| !clean_absolute(Path::new(path)))
        {
            return Err(Fault::invalid(
                "容器工作目录必须是绝对 Linux 路径且不能包含空字符",
            ));
        }
        self.limits.validate().map_err(Fault::invalid)?;
        Ok(())
    }
}

#[cfg(test)]
#[test]
fn cpu_cores_network_mode_merge_preserves_legacy_digest_and_host() {
    use serde_json::json;
    let legacy = json!({"mode":"docker","image":"local","ports":[],"mounts":[],"args":[]});
    let mut source = legacy.clone();
    source["cpuCores"] = json!([4.0, 0, 2]);
    source["networkMode"] = json!("host");
    let host: Config = serde_json::from_value(source.clone()).unwrap();
    assert!(host.validate().is_ok());
    assert_eq!(host.cpuset(), "0,2,4");
    let mut edit: Config = serde_json::from_value(legacy.clone()).unwrap();
    edit.merge_placement(Some(&host));
    assert_eq!(edit, host);
    edit.ports
        .push(serde_json::from_value(json!({"hostPort":1,"containerPort":1})).unwrap());
    assert!(edit.validate().is_err());
    edit.network_mode = Some(NetworkMode::Bridge);
    edit.cpu_cores = Some(vec![]);
    edit.merge_placement(Some(&host));
    assert!(edit.validate().is_ok());
    edit.ports.clear();
    assert_eq!(serde_json::to_value(edit).unwrap(), legacy);
    for bad in [json!("none"), json!("HOST"), json!(null)] {
        source["networkMode"] = bad;
        assert!(serde_json::from_value::<Config>(source.clone()).is_err());
    }
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum PortProtocol {
    #[default]
    Tcp,
    Udp,
}
impl PortProtocol {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Tcp => "tcp",
            Self::Udp => "udp",
        }
    }

    fn is_tcp(&self) -> bool {
        *self == Self::Tcp
    }
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Port {
    #[serde(deserialize_with = "deserialize_port")]
    pub host_port: u16,
    #[serde(deserialize_with = "deserialize_port")]
    pub container_port: u16,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub host_ip: Option<String>,
    #[serde(default, skip_serializing_if = "PortProtocol::is_tcp")]
    pub protocol: PortProtocol,
}

fn deserialize_port<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<u16, D::Error> {
    struct PortVisitor;
    impl serde::de::Visitor<'_> for PortVisitor {
        type Value = u16;

        fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("1 到 65535 之间的整数端口")
        }

        fn visit_u64<E: serde::de::Error>(self, value: u64) -> Result<u16, E> {
            u16::try_from(value)
                .ok()
                .filter(|port| *port != 0)
                .ok_or_else(|| E::invalid_value(serde::de::Unexpected::Unsigned(value), &self))
        }

        fn visit_i64<E: serde::de::Error>(self, value: i64) -> Result<u16, E> {
            u16::try_from(value)
                .ok()
                .filter(|port| *port != 0)
                .ok_or_else(|| E::invalid_value(serde::de::Unexpected::Signed(value), &self))
        }

        fn visit_f64<E: serde::de::Error>(self, value: f64) -> Result<u16, E> {
            if (1.0..=f64::from(u16::MAX)).contains(&value) && value.fract() == 0.0 {
                Ok(value as u16)
            } else {
                Err(E::invalid_value(serde::de::Unexpected::Float(value), &self))
            }
        }
    }
    deserializer.deserialize_any(PortVisitor)
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Mount {
    pub source: String,
    pub target: String,
    #[serde(default)]
    pub read_only: bool,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum State {
    #[default]
    Stopped,
    Starting,
    Running,
    Stopping,
    Exited,
    Unknown,
}
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Run {
    pub run_id: Uuid,
    pub mode: Mode,
    pub state: State,
    pub container_id: String,
    pub started_at: String,
    pub started_at_ms: Option<i64>,
    pub exited_at_ms: Option<i64>,
    pub exit_code: Option<i32>,
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub oom_killed: bool,
}
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Instance {
    pub instance_id: Uuid,
    pub name: String,
    pub revision: u64,
    pub state: State,
    pub config: Config,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub run: Option<Run>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Binding {
    pub nonce: Uuid,
    pub digest: String,
    pub container_id: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub resource_unverified: bool,
}
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct EngineBinding {
    pub socket_path: PathBuf,
    pub id: String,
}
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Entry {
    pub instance: Instance,
    pub binding: Option<Binding>,
    pub history: BTreeMap<Uuid, Run>,
    // 实例事件策略与运行时状态；旧状态文件缺省时保持关闭与归零。
    #[serde(default)]
    pub events: crate::events::EventPolicy,
    #[serde(default)]
    pub event_state: crate::events::EventRuntimeState,
    // 用户明确要求停止的运行代次；崩溃重启不得复活它。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub manual_stop_run_id: Option<Uuid>,
    // 已做过一次崩溃判定的退出代次；同一代次不重复触发。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_handled_crash_run_id: Option<Uuid>,
}
#[derive(Debug, Deserialize, Serialize)]
pub struct Data {
    pub version: u32,
    pub engine: Option<EngineBinding>,
    pub retiring: bool,
    pub instances: BTreeMap<Uuid, Entry>,
    pub operations: BTreeMap<String, Operation>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_autostart_boot_id: Option<String>,
}
impl Default for Data {
    fn default() -> Self {
        Self {
            version: 1,
            engine: None,
            retiring: false,
            instances: BTreeMap::new(),
            operations: BTreeMap::new(),
            last_autostart_boot_id: None,
        }
    }
}
impl Data {
    pub fn pending_for(&self, instance_id: Uuid) -> Option<&str> {
        self.operations.iter().find_map(|(id, op)| {
            (op.instance_id == instance_id && op.phase.is_some()).then_some(id.as_str())
        })
    }
}
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Operation {
    pub instance_id: Uuid,
    pub digest: String,
    pub phase: Option<Phase>,
    pub result: Option<Result<Value, Fault>>,
}
#[derive(Clone, Debug, Deserialize, Serialize)]
pub enum Phase {
    Creating,
    Starting {
        before: Option<String>,
    },
    Stopping {
        started_at: String,
        // 旧 Worker 仍可读取这一阶段，只按原停止对账规则处理。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        command: Option<CommandStop>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        kill_run_id: Option<Uuid>,
    },
    // 只要原完整容器 ID 仍在，迟到的 Engine 控制就可能命中同 ID 上的新运行。
    StopUnconfirmed {
        container_id: String,
    },
    Removing {
        delete_instance: bool,
        container_id: String,
    },
}
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct CommandStop {
    pub container_id: String,
    pub run_id: Uuid,
    pub deadline_ms: i64,
    pub forced: bool,
}
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub enum Lifecycle {
    Start,
    Stop,
    Kill,
    Restart,
    Delete,
    DeleteKeepData,
    DeleteOwned,
}
#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Target {
    pub instance_id: Uuid,
    pub run_id: Option<Uuid>,
    #[serde(skip_deserializing, skip_serializing_if = "String::is_empty")]
    pub stop_input: String,
}
impl Target {
    pub fn validate_stop_input(&self) -> Result<(), Fault> {
        if self.stop_input.len() > 4096 || self.stop_input.contains('\0') {
            return Err(Fault::invalid(
                "Docker 停止命令不能包含空字符，UTF-8 编码后不能超过 4096 字节；未发送输入",
            ));
        }
        Ok(())
    }
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Save {
    pub instance_id: Option<Uuid>,
    pub create_id: Option<Uuid>,
    pub expected_engine_id: Option<String>,
    pub expected_image_id: Option<String>,
    pub name: String,
    pub config: Config,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
enum FaultCode {
    Invalid,
    Missing,
    Unavailable,
    Unknown,
    Internal,
}
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Fault {
    code: FaultCode,
    pub message: String,
}
impl Fault {
    pub fn invalid(message: impl Into<String>) -> Self {
        Self {
            code: FaultCode::Invalid,
            message: message.into(),
        }
    }
    pub fn missing(message: impl Into<String>) -> Self {
        Self {
            code: FaultCode::Missing,
            message: message.into(),
        }
    }
    pub fn unavailable(message: impl Into<String>) -> Self {
        Self {
            code: FaultCode::Unavailable,
            message: message.into(),
        }
    }
    pub fn unknown(message: impl Into<String>) -> Self {
        Self {
            code: FaultCode::Unknown,
            message: message.into(),
        }
    }
    pub fn internal(error: impl std::fmt::Display) -> Self {
        Self {
            code: FaultCode::Internal,
            message: error.to_string(),
        }
    }
    pub fn is_unavailable(&self) -> bool {
        matches!(self.code, FaultCode::Unavailable)
    }
    pub fn into_stream(self) -> StreamError {
        let code = match self.code {
            FaultCode::Invalid => StreamCode::InvalidArgument,
            FaultCode::Missing => StreamCode::NotFound,
            FaultCode::Unavailable | FaultCode::Unknown => StreamCode::Unavailable,
            FaultCode::Internal => StreamCode::Internal,
        };
        StreamError {
            code,
            message: self.message,
        }
    }
}
impl From<Fault> for CallError {
    fn from(value: Fault) -> Self {
        let code = match value.code {
            FaultCode::Invalid => CallCode::InvalidArgument,
            FaultCode::Missing => CallCode::NotFound,
            FaultCode::Unavailable => CallCode::Unavailable,
            FaultCode::Unknown => CallCode::OutcomeUnknown,
            FaultCode::Internal => CallCode::Internal,
        };
        Self {
            code,
            message: value.message,
        }
    }
}
impl std::fmt::Display for Fault {
    fn fmt(&self, fmt: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        fmt.write_str(&self.message)
    }
}
impl std::error::Error for Fault {}
