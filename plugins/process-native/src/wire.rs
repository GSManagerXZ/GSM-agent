use gsm_plugin_sdk::CallCode;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Hello {
    pub protocol: u32,
    pub node_id: Uuid,
    pub owner_id: Uuid,
    #[serde(default)]
    pub terminal_attach: bool,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub resource_protocol: u32,
    #[serde(default, skip_serializing_if = "is_false")]
    pub resource_environment: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub stop_control: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub event_policy: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub scheduled_control: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub create_id: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub cpu_cores: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub native_interrupt: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub native_console_input: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub java_home: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub jdk_guard: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub resolve_save: bool,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub storage_quota_version: u32,
}

fn is_false(value: &bool) -> bool {
    !*value
}

fn is_zero(value: &u32) -> bool {
    *value == 0
}
pub const RESOURCE_PROTOCOL: u32 = 1;

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Request {
    pub request_id: Uuid,
    pub command: Command,
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Command {
    Invoke {
        action: String,
        input: Value,
        task_id: Option<String>,
    },
    Edit {
        request_id: String,
        input: Value,
    },
    WriteStdin {
        task_id: String,
        input: crate::model::SendCommandInput,
    },
    ApplyConfig {
        config: crate::run_logs::LogConfig,
    },
    LogConfig,
    FindOperation {
        task_id: String,
        fingerprint: String,
    },
    Terminal {
        operation: crate::terminal::Operation,
    },
    ResourceSample {
        query: gsm_plugin_sdk::resource::ResourceQuery,
    },
    Check,
    Retire,
    JdkGuard { environment_id: Option<Uuid> },
    /// Worker 在 Agent 启动后上报宿主 Agent 的 boot_id；Runner 对同一标识只触发一轮自启动。
    AgentBoot {
        boot_id: String,
    },
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Reply {
    pub request_id: Uuid,
    pub result: Answer,
}

pub type Answer = Result<Value, Fault>;

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Fault {
    pub code: CallCode,
    pub message: String,
}

impl Fault {
    pub fn invalid(msg: impl Into<String>) -> Self {
        Self {
            code: CallCode::InvalidArgument,
            message: msg.into(),
        }
    }
    pub fn missing(msg: impl Into<String>) -> Self {
        Self {
            code: CallCode::NotFound,
            message: msg.into(),
        }
    }
    pub fn internal(msg: impl std::fmt::Display) -> Self {
        Self {
            code: CallCode::Internal,
            message: msg.to_string(),
        }
    }
    pub fn unavailable(msg: impl Into<String>) -> Self {
        Self {
            code: CallCode::Unavailable,
            message: msg.into(),
        }
    }
    pub fn unknown(msg: impl Into<String>) -> Self {
        Self {
            code: CallCode::OutcomeUnknown,
            message: msg.into(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn legacy_hello_stays_compatible_and_does_not_claim_resources() {
        let legacy = json!({"protocol":1,"nodeId":Uuid::new_v4(),"ownerId":Uuid::new_v4(),"terminalAttach":true});
        let mut hello: Hello = serde_json::from_value(legacy.clone()).unwrap();
        assert_eq!(hello.resource_protocol, 0);
        assert!(!hello.event_policy);
        assert!(!hello.scheduled_control);
        assert!(!hello.create_id);
        assert!(!hello.cpu_cores);
        assert!(!hello.native_interrupt);
        assert!(!hello.native_console_input);
        assert!(!hello.java_home);
        assert!(!hello.resolve_save);
        assert_eq!(hello.storage_quota_version, 0);
        assert_eq!(serde_json::to_value(&hello).unwrap(), legacy);
        hello.native_interrupt = true;
        hello.native_console_input = true;
        assert_eq!(
            serde_json::to_value(&hello).unwrap()["nativeInterrupt"],
            true
        );
        hello.resource_protocol = RESOURCE_PROTOCOL;
        hello.create_id = true;
        let encoded = serde_json::to_value(hello).unwrap();
        assert_eq!(encoded["resourceProtocol"], 1);
        assert_eq!(encoded["createId"], true);
        assert_eq!(encoded["nativeConsoleInput"], true);
    }

    #[test]
    fn agent_boot_command_round_trips_with_a_tagged_kind() {
        let request = Request {
            request_id: Uuid::new_v4(),
            command: Command::AgentBoot {
                boot_id: "boot-1".into(),
            },
        };
        let encoded = serde_json::to_value(&request).unwrap();
        assert_eq!(encoded["command"]["kind"], "agent_boot");
        assert_eq!(encoded["command"]["boot_id"], "boot-1");
        let decoded: Request = serde_json::from_value(encoded).unwrap();
        assert!(matches!(
            decoded.command,
            Command::AgentBoot { boot_id } if boot_id == "boot-1"
        ));
    }
}

impl From<Fault> for gsm_plugin_sdk::CallError {
    fn from(value: Fault) -> Self {
        Self {
            code: value.code,
            message: value.message,
        }
    }
}
