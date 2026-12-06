use anyhow::{Context, Result, bail};
use serde::{Deserialize, Deserializer, Serialize};
use sha2::{Digest, Sha256};
use std::fs;
use std::path::{Path, PathBuf};
use uuid::Uuid;

use crate::model::PROTOCOL_VERSION;

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ActivationMarker {
    pub protocol: u32,
    pub node_id: Uuid,
    pub binary_sha256: String,
    pub request_id: Uuid,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NodeIdentity {
    #[serde(deserialize_with = "deserialize_node_id")]
    pub node_id: Uuid,
}

fn deserialize_node_id<'de, D>(deserializer: D) -> std::result::Result<Uuid, D::Error>
where
    D: Deserializer<'de>,
{
    let encoded = String::deserialize(deserializer)?;
    Uuid::parse_str(&encoded).map_err(serde::de::Error::custom)
}

#[derive(Debug)]
pub struct Activation {
    pub marker: ActivationMarker,
    pub binary: PathBuf,
}

pub fn read_node_identity(state_dir: &Path) -> Result<NodeIdentity> {
    let path = state_dir.join("node-identity.json");
    let bytes =
        fs::read(&path).with_context(|| format!("cannot read node identity {}", path.display()))?;
    let identity: NodeIdentity =
        serde_json::from_slice(&bytes).context("invalid node-identity.json")?;
    Ok(identity)
}

pub fn read_and_consume(state_dir: &Path, expected_node_id: Uuid) -> Result<Activation> {
    let dir = state_dir.join("terminal-pty");
    let marker_path = dir.join("activate.marker");
    let activate_path = dir.join("activate");
    let marker_bytes = fs::read(&marker_path).context("activation marker is unavailable")?;
    let marker: ActivationMarker =
        serde_json::from_slice(&marker_bytes).context("activation marker is invalid")?;
    if marker.protocol != PROTOCOL_VERSION {
        bail!("activation protocol mismatch");
    }
    if marker.node_id != expected_node_id {
        bail!("activation node identity mismatch");
    }
    let binary = std::env::current_exe().context("cannot resolve activated runner executable")?;
    let executable_hash = sha256_file(&binary)?;
    if !constant_time_eq(
        executable_hash.as_bytes(),
        marker.binary_sha256.to_ascii_lowercase().as_bytes(),
    ) {
        bail!("activation binary digest mismatch");
    }
    let activate_hash =
        sha256_file(&activate_path).context("activated runner copy is unavailable")?;
    if !constant_time_eq(
        activate_hash.as_bytes(),
        marker.binary_sha256.to_ascii_lowercase().as_bytes(),
    ) {
        bail!("activation copy digest mismatch");
    }

    let current_marker: ActivationMarker = serde_json::from_slice(
        &fs::read(&marker_path).context("activation marker changed during validation")?,
    )
    .context("activation marker changed during validation")?;
    if current_marker.request_id != marker.request_id {
        bail!("activation request was replaced during validation");
    }
    fs::remove_file(&marker_path).context("cannot consume activation marker")?;
    fs::remove_file(&activate_path).context("cannot consume activated runner copy")?;
    Ok(Activation { marker, binary })
}

fn sha256_file(path: &Path) -> Result<String> {
    let bytes = fs::read(path).with_context(|| format!("cannot hash {}", path.display()))?;
    Ok(hex::encode(Sha256::digest(bytes)))
}

fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    left.len() == right.len()
        && left
            .iter()
            .zip(right)
            .fold(0u8, |diff, (a, b)| diff | (a ^ b))
            == 0
}
