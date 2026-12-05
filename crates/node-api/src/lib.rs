#![forbid(unsafe_code)]

mod access;
mod connection;
mod identity;
mod server;
mod state;
mod tls;

pub use access::{AccessInfo, CONNECTION_INFO_FILE};
pub use connection::{ConnectError, Connection};
pub use identity::{ConfiguredTls, Identity};
pub use server::{Backend, ServeError, serve};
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
