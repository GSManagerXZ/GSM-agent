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
    if uri.scheme_str() != Some("https")
        || authority.host().is_empty()
        || authority.as_str().contains('@')
        || authority.as_str().ends_with(':')
        || (authority.port().is_some() && authority.port_u16().is_none())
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
