use gsm_plugin_sdk::resource::ResourceLimits;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[path = "../../instance_cpu.rs"]
pub mod cpu;
#[cfg(windows)]
pub const MAX_CORE: u16 = usize::BITS as u16 - 1;
#[cfg(target_os = "linux")]
pub const MAX_CORE: u16 = libc::CPU_SETSIZE as u16 - 1;

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    Native,
    Pty,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Config {
    pub mode: Mode,
    pub program: String,
    pub args: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    #[serde(default = "record_default")]
    pub record_logs: bool,
    #[serde(default, skip_serializing_if = "ResourceLimits::is_empty")]
    pub limits: ResourceLimits,
    #[serde(
        default,
        deserialize_with = "cpu::decode",
        skip_serializing_if = "Option::is_none"
    )]
    pub cpu_cores: Option<Vec<u16>>,
    // 外层 None 为旧请求省略；Some(None) 仅用于显式清除，落盘前归一化。
    #[serde(
        default,
        deserialize_with = "binding",
        skip_serializing_if = "Option::is_none"
    )]
    pub environment_id: Option<Option<Uuid>>,
    #[serde(
        default,
        deserialize_with = "dimension",
        skip_serializing_if = "Option::is_none"
    )]
    pub cols: Option<u16>,
    #[serde(
        default,
        deserialize_with = "dimension",
        skip_serializing_if = "Option::is_none"
    )]
    pub rows: Option<u16>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub stop_on_stdin_eof: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub managed_stdin: Option<bool>,
}

fn dimension<'de, D: serde::Deserializer<'de>>(decoder: D) -> Result<Option<u16>, D::Error> {
    let value = f64::deserialize(decoder)?;
    if value.fract() == 0.0 && (1.0..=f64::from(u16::MAX)).contains(&value) {
        Ok(Some(value as u16))
    } else {
        Err(serde::de::Error::custom("PTY 尺寸必须是正整数"))
    }
}

fn binding<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<Option<Uuid>>, D::Error> {
    Option::<Uuid>::deserialize(d).map(Some)
}

impl Config {
    pub fn java(&self, state: &std::path::Path) -> anyhow::Result<Option<gsm_java_home::Java>> {
        self.environment_id
            .flatten()
            .map(|id| gsm_java_home::Java::resolve(state, id))
            .transpose()
    }

    pub fn validate_limits(&self) -> Result<(), &'static str> {
        self.limits.validate()?;
        if let Some(cores) = &self.cpu_cores {
            if !cores.is_empty() && self.mode == Mode::Pty {
                return Err("PTY 不支持 CPU 绑定；切换前请用空数组解除绑定");
            }
            if cores.iter().any(|&core| core > MAX_CORE) {
                return Err(if cfg!(windows) {
                    "Windows 单处理器组的 CPU 编号须为 0 至 63"
                } else {
                    "当前 Linux 亲和性掩码支持的 CPU 编号为 0 至 1023"
                });
            }
        }
        if self.mode == Mode::Pty && !self.limits.is_empty() {
            return Err("PTY 不支持普通进程资源限额");
        }
        Ok(())
    }

    pub fn validate_dimensions(&self) -> Result<(), &'static str> {
        if self.mode == Mode::Native && (self.cols.is_some() || self.rows.is_some()) {
            return Err("普通原生进程不能指定 PTY 尺寸");
        }
        if self
            .cols
            .is_some_and(|value| !(1..=gsm_pty_runtime::MAX_COLS).contains(&value))
            || self
                .rows
                .is_some_and(|value| !(1..=gsm_pty_runtime::MAX_ROWS).contains(&value))
        {
            return Err("PTY 尺寸超出支持范围");
        }
        Ok(())
    }
}

fn record_default() -> bool {
    true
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

impl State {
    pub fn busy(self) -> bool {
        matches!(
            self,
            Self::Starting | Self::Running | Self::Stopping | Self::Unknown
        )
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Run {
    pub run_id: Uuid,
    pub mode: Mode,
    pub state: State,
    pub record_logs: bool,
    pub started_at_ms: Option<u64>,
    pub exited_at_ms: Option<u64>,
    pub exit_code: Option<i64>,
    pub signal: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signal_name: Option<String>,
    #[serde(default)]
    pub terminal_capable: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub managed_stdin: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cols: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rows: Option<u16>,
    pub pid: Option<u32>,
    pub error: Option<String>,
}

impl Run {
    pub fn starting(config: &Config) -> Self {
        Self {
            run_id: Uuid::new_v4(),
            mode: config.mode,
            state: State::Starting,
            record_logs: config.mode == Mode::Native && config.record_logs,
            started_at_ms: None,
            exited_at_ms: None,
            exit_code: None,
            signal: None,
            signal_name: None,
            terminal_capable: false,
            managed_stdin: false,
            cols: None,
            rows: None,
            pid: None,
            error: None,
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Instance {
    pub instance_id: Uuid,
    pub name: String,
    pub config: Config,
    pub revision: u64,
    pub state: State,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub run: Option<Run>,
    #[serde(default)]
    pub events: crate::events::EventPolicy,
    #[serde(default)]
    pub event_state: crate::events::EventRuntimeState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub manual_stop_run_id: Option<Uuid>,
}

impl Instance {
    pub fn set_run(&mut self, run: Run) {
        self.state = run.state;
        self.run = Some(run);
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum Lifecycle {
    Start,
    Stop,
    Restart,
    StopGracefully,
    Kill,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SendCommandInput {
    pub instance_id: Uuid,
    pub run_id: Uuid,
    pub text: String,
}

impl SendCommandInput {
    pub fn line(&self) -> Result<Vec<u8>, crate::wire::Fault> {
        if self.instance_id.is_nil() || self.run_id.is_nil() {
            return Err(crate::wire::Fault::invalid("输入需要非空实例 ID 和运行 ID"));
        }
        if !(1..=4095).contains(&self.text.len()) || self.text.contains(['\0', '\r', '\n']) {
            return Err(crate::wire::Fault::invalid(
                "命令须为不含 NUL、CR、LF 的 1 到 4095 个 UTF-8 字节；未写入",
            ));
        }
        let mut bytes = self.text.as_bytes().to_vec();
        bytes.push(b'\n');
        Ok(bytes)
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct LifecycleInput {
    pub instance_id: Uuid,
    pub run_id: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop_input: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Save {
    pub instance_id: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub create_id: Option<Uuid>,
    pub name: String,
    pub config: Config,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn empty_limits_keep_legacy_serialization_and_pty_rejects_limits() {
        let legacy = json!({"mode":"native","program":"test","args":[],"recordLogs":true});
        let empty: Config =
            serde_json::from_value(json!({"mode":"native","program":"test","args":[],"limits":{}}))
                .unwrap();
        assert_eq!(serde_json::to_value(empty).unwrap(), legacy);
        let pty: Config = serde_json::from_value(
            json!({"mode":"pty","program":"test","args":[],"limits":{"taskLimit":1}}),
        )
        .unwrap();
        assert!(pty.validate_limits().is_err());
        let native: Config = serde_json::from_value(json!({"mode":"native","program":"test","args":[],"limits":{"memoryBytes":"4096","taskLimit":1}})).unwrap();
        assert!(native.validate_limits().is_ok());
        let zero: Config = serde_json::from_value(
            json!({"mode":"native","program":"test","args":[],"limits":{"taskLimit":0}}),
        )
        .unwrap();
        assert!(zero.validate_limits().is_err());
    }

    #[test]
    fn legacy_instances_gain_default_event_policy_and_runtime_state() {
        use crate::events::{EventPolicy, EventRuntimeState};
        let legacy = json!({"instanceId":Uuid::new_v4(),"name":"old","config":{"mode":"native","program":"test","args":[]},"revision":1,"state":"stopped"});
        let instance: Instance = serde_json::from_value(legacy).unwrap();
        assert_eq!(instance.events, EventPolicy::default());
        assert_eq!(instance.event_state, EventRuntimeState::default());
        assert_eq!(instance.manual_stop_run_id, None);
        let saved = serde_json::to_value(&instance).unwrap();
        assert_eq!(
            saved["events"],
            serde_json::to_value(EventPolicy::default()).unwrap()
        );
        assert_eq!(
            saved["eventState"],
            serde_json::to_value(EventRuntimeState::default()).unwrap()
        );
        assert!(saved.get("manualStopRunId").is_none());
    }

    #[test]
    fn only_pty_accepts_supported_integer_dimensions() {
        let config = |mode, cols| {
            serde_json::from_value::<Config>(
                json!({"mode":mode,"program":"test","args":[],"cols":cols,"rows":27.0}),
            )
        };
        let pty = config("pty", 86.0).unwrap();
        assert_eq!((pty.cols, pty.rows), (Some(86), Some(27)));
        assert!(pty.validate_dimensions().is_ok());
        assert!(
            config("native", 86.0)
                .unwrap()
                .validate_dimensions()
                .is_err()
        );
        assert!(config("pty", 0.0).is_err());
        assert!(config("pty", 86.5).is_err());
        assert!(config("pty", 501.0).unwrap().validate_dimensions().is_err());
    }
}

pub fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |time| time.as_millis() as u64)
}
