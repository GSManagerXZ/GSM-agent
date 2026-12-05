use std::{fmt, path::Path};

use http::Uri;
use serde::{Deserialize, Serialize};
use zeroize::Zeroize;

use crate::{StateError, state};

pub const CONNECTION_INFO_FILE: &str = "connection-info.json";

#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AccessInfo {
    pub endpoint: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fingerprint: Option<String>,
    pub token: String,
}

impl AccessInfo {
    pub fn read(path: &Path) -> Result<Self, StateError> {
        state::read_json(path)
    }

    pub fn from_state(state_dir: &Path) -> Result<Self, StateError> {
        state::private_dir(state_dir)?;
        let path = state_dir.join(CONNECTION_INFO_FILE);
        state::private_file(&path)?;
        Self::read(&path)
    }
}

impl fmt::Debug for AccessInfo {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AccessInfo").finish_non_exhaustive()
    }
}

pub(crate) fn endpoint_uri(endpoint: &str) -> Option<Uri> {
    let uri: Uri = endpoint.parse().ok()?;
    let authority = uri.authority()?;
    if !matches!(uri.scheme_str(), Some("https" | "http"))
        || authority.host().is_empty()
        || authority.as_str().contains('@')
        // 溢出或空端口的 port() 也可能是 None，不能当作未写端口。
        || (authority.as_str() != authority.host() && !matches!(authority.port_u16(), Some(1..)))
        || uri.query().is_some()
        || uri.path() != "/"
        || endpoint.contains('#')
    {
        return None;
    }
    Some(uri)
}

pub(crate) fn valid_token(token: &str) -> bool {
    let unpadded = token.trim_end_matches('=');
    !unpadded.is_empty()
        && unpadded.bytes().all(|b| {
            b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~' | b'+' | b'/')
        })
}

impl Drop for AccessInfo {
    fn drop(&mut self) {
        self.token.zeroize();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_only_valid_authorities_for_both_transports() {
        for scheme in ["http", "https"] {
            for address in ["localhost", "localhost:4941", "[::1]", "[::1]:4941"] {
                assert!(endpoint_uri(&format!("{scheme}://{address}")).is_some());
            }
            for address in [
                "localhost:",
                "localhost:0",
                "localhost:65536",
                "[::1]:bad",
                "user@localhost",
                "localhost/path",
                "localhost?token=x",
                "localhost#fragment",
            ] {
                assert!(
                    endpoint_uri(&format!("{scheme}://{address}")).is_none(),
                    "{address}"
                );
            }
        }
    }
}
