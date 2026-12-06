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
}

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
    Check,
    Retire,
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

impl From<Fault> for gsm_plugin_sdk::CallError {
    fn from(value: Fault) -> Self {
        Self {
            code: value.code,
            message: value.message,
        }
    }
}
