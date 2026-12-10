#![deny(unsafe_code)]

mod access;
mod connection;
mod file_transfer;
mod identity;
mod listener;
mod package;
mod server;
mod state;
mod tls;

pub use access::{AccessInfo, CONNECTION_INFO_FILE};
pub use connection::{ConnectError, Connection};
pub use file_transfer::{
    FileTransfer, TransferBody, TransferBytes, TransferDownload, TransferGrant,
};
pub use identity::{ConfiguredTls, Identity};
pub use listener::bind_tcp_listener;
pub use package::PackageMaintenance;
pub use server::{
    Backend, PluginManagement, ResourceEvents, Resources, ServeError, TaskManagement, Terminal,
    TerminalEvents, serve,
};
pub use state::StateError;

pub mod proto {
    tonic::include_proto!("gsm.agent.v1");
}

pub const DESCRIPTOR_SET: &[u8] = tonic::include_file_descriptor_set!("gsm-agent-v1");

pub const R1_METHODS: &[(&str, &str)] = &[
    ("gsm.agent.v1.NodeService", "GetNodeInfo"),
    ("gsm.agent.v1.NodeService", "ListCapabilities"),
    ("gsm.agent.v1.PluginService", "Invoke"),
];

pub const TASK_METHODS: &[(&str, &str)] = &[
    ("gsm.agent.v1.TaskService", "GetTask"),
    ("gsm.agent.v1.TaskService", "CancelTask"),
];

pub const PLUGIN_MANAGEMENT_METHODS: &[(&str, &str)] = &[
    ("gsm.agent.v1.PluginManagementService", "ListPlugins"),
    ("gsm.agent.v1.PluginManagementService", "InstallPlugin"),
    ("gsm.agent.v1.PluginManagementService", "SetPluginEnabled"),
    ("gsm.agent.v1.PluginManagementService", "ForceStopPlugin"),
    ("gsm.agent.v1.PluginManagementService", "UninstallPlugin"),
    ("gsm.agent.v1.PluginManagementService", "ReloadPlugin"),
    ("gsm.agent.v1.PluginManagementService", "GetPluginConfig"),
    ("gsm.agent.v1.PluginManagementService", "SavePluginConfig"),
];
