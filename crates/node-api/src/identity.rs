use std::{
    io,
    path::{Path, PathBuf},
};

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use zeroize::Zeroizing;

use crate::{AccessInfo, CONNECTION_INFO_FILE, StateError, access, state, tls};

const IDENTITY_FILE: &str = "node-identity.json";

pub struct ConfiguredTls {
    pub cert_path: PathBuf,
    pub key_path: PathBuf,
    pub publish_fingerprint: bool,
}

pub struct Identity {
    node_id: String,
    token: Zeroizing<String>,
    tls: TlsMaterial,
    fingerprint: Option<String>,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct StoredIdentity {
    node_id: String,
    token: String,
    certificate_pem: String,
    private_key_pem: String,
}

impl Drop for StoredIdentity {
    fn drop(&mut self) {
        use zeroize::Zeroize;
        self.token.zeroize();
        self.private_key_pem.zeroize();
    }
}

struct TlsMaterial {
    certificate: Zeroizing<Vec<u8>>,
    private_key: Zeroizing<Vec<u8>>,
}

impl Identity {
    /// 目录必须已经存在，且只有节点运行账户（以及平台必要的管理账户）可访问。
    pub fn load_or_create(
        state_dir: &Path,
        configured_tls: Option<ConfiguredTls>,
    ) -> Result<Self, StateError> {
        state::private_dir(state_dir)?;
        let configured = match configured_tls {
            Some(config) => {
                let material = TlsMaterial {
                    certificate: state::read_bytes(&config.cert_path)?,
                    private_key: state::read_bytes(&config.key_path)?,
                };
                let digest = material.validate()?;
                Some((
                    material,
                    config.publish_fingerprint.then(|| hex::encode(digest)),
                ))
            }
            None => None,
        };
        let path = state_dir.join(IDENTITY_FILE);
        let mut stored = match read_identity(&path) {
            Ok(stored) => stored,
            Err(StateError::Io(err)) if err.kind() == io::ErrorKind::NotFound => {
                let created = StoredIdentity::generate()?;
                match state::write_json(state_dir, &path, &created, false) {
                    Ok(()) => created,
                    Err(StateError::Io(err)) if err.kind() == io::ErrorKind::AlreadyExists => {
                        read_identity(&path)?
                    }
                    Err(err) => return Err(err),
                }
            }
            Err(err) => return Err(err),
        };
        let (tls, fingerprint) = match configured {
            Some(value) => value,
            None => {
                let material = TlsMaterial {
                    certificate: Zeroizing::new(
                        std::mem::take(&mut stored.certificate_pem).into_bytes(),
                    ),
                    private_key: Zeroizing::new(
                        std::mem::take(&mut stored.private_key_pem).into_bytes(),
                    ),
                };
                let digest = material.validate()?;
                (material, Some(hex::encode(digest)))
            }
        };
        Ok(Self {
            node_id: std::mem::take(&mut stored.node_id),
            token: Zeroizing::new(std::mem::take(&mut stored.token)),
            tls,
            fingerprint,
        })
    }

    /// 安装在宿主的日志边界，防止请求号或 Worker 消息意外带回节点凭据。
    pub fn log_redactor(&self) -> impl Fn(&str) -> String + Send + Sync + 'static {
        let token = self.token.clone();
        let key = self.tls.private_key.clone();
        move |line| {
            let mut filtered = line.replace(token.as_str(), "[REDACTED]");
            if let Ok(pem) = std::str::from_utf8(&key) {
                for fragment in pem.lines().map(str::trim).filter(|s| !s.is_empty()) {
                    filtered = filtered.replace(fragment, "[REDACTED]");
                }
            }
            filtered
        }
    }

    pub fn node_id(&self) -> &str {
        &self.node_id
    }

    /// 宿主绑定监听后，按客户端真正可达的地址发布接入信息。
    pub fn publish_access(&self, state_dir: &Path, endpoint: &str) -> Result<(), StateError> {
        access::endpoint_uri(endpoint).ok_or(StateError::InvalidEndpoint)?;
        state::private_dir(state_dir)?;
        let path = state_dir.join(CONNECTION_INFO_FILE);
        match state::private_file(&path) {
            Ok(()) => {}
            Err(StateError::Io(err)) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(err),
        }
        state::write_json(
            state_dir,
            &path,
            &AccessInfo {
                endpoint: endpoint.into(),
                fingerprint: self.fingerprint.clone(),
                token: self.token.as_str().to_owned(),
            },
            true,
        )
    }

    pub(crate) fn token_hash(&self) -> [u8; 32] {
        Sha256::digest(self.token.as_bytes()).into()
    }

    pub(crate) fn tonic_identity(&self) -> tonic::transport::Identity {
        tonic::transport::Identity::from_pem(&*self.tls.certificate, &*self.tls.private_key)
    }
}

impl TlsMaterial {
    fn validate(&self) -> Result<[u8; 32], StateError> {
        tls::validate_identity(&self.certificate, &self.private_key)
    }
}

impl StoredIdentity {
    fn generate() -> Result<Self, StateError> {
        let mut node_id = [0u8; 16];
        let mut token = Zeroizing::new([0u8; 32]);
        getrandom::fill(&mut node_id).map_err(|_| StateError::Random)?;
        getrandom::fill(&mut *token).map_err(|_| StateError::Random)?;
        let rcgen::CertifiedKey { cert, signing_key } = rcgen::generate_simple_self_signed(vec![
            "localhost".into(),
            "127.0.0.1".into(),
            "::1".into(),
        ])
        .map_err(|_| StateError::GenerateCertificate)?;
        Ok(Self {
            node_id: hex::encode(node_id),
            token: URL_SAFE_NO_PAD.encode(token.as_slice()),
            certificate_pem: cert.pem(),
            private_key_pem: signing_key.serialize_pem(),
        })
    }
}

fn read_identity(path: &Path) -> Result<StoredIdentity, StateError> {
    state::private_file(path)?;
    let stored: StoredIdentity = state::read_json(path)?;
    let decoded = URL_SAFE_NO_PAD.decode(&stored.token).map(Zeroizing::new);
    if stored.node_id.len() != 32
        || !stored.node_id.bytes().all(|byte| byte.is_ascii_hexdigit())
        || !matches!(decoded, Ok(ref token) if token.len() == 32)
    {
        return Err(StateError::InvalidState);
    }
    Ok(stored)
}
