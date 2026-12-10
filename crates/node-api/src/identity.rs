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
    tls: Option<TlsMaterial>,
    fingerprint: Option<String>,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct StoredIdentity {
    node_id: String,
    token: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    certificate_pem: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    private_key_pem: Option<String>,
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
        Self::load(state_dir, configured_tls, true)
    }

    pub fn load_or_create_plaintext(state_dir: &Path) -> Result<Self, StateError> {
        Self::load(state_dir, None, false)
    }

    /// 仅轮换连接令牌；保留节点编号和 TLS 证书，并通过原子替换持久化。
    pub fn rotate_token(state_dir: &Path) -> Result<(), StateError> {
        state::private_dir(state_dir)?;
        let path = state_dir.join(IDENTITY_FILE);
        let mut stored = read_identity(&path)?;
        let mut token = Zeroizing::new([0u8; 32]);
        getrandom::fill(&mut *token).map_err(|_| StateError::Random)?;
        stored.token = URL_SAFE_NO_PAD.encode(token.as_slice());
        state::write_json(state_dir, &path, &stored, true)?;
        update_cached_access(state_dir, |access| access.token.clone_from(&stored.token))
    }

    /// 仅重新生成 Agent 自管自签 TLS 材料，拒绝无本机证书的节点。
    pub fn resign_self_signed(state_dir: &Path) -> Result<(), StateError> {
        state::private_dir(state_dir)?;
        let path = state_dir.join(IDENTITY_FILE);
        let mut stored = read_identity(&path)?;
        if stored.certificate_pem.is_some() != stored.private_key_pem.is_some() {
            return Err(StateError::InvalidIdentity);
        }
        stored.generate_certificate()?;
        let certificate = stored
            .certificate_pem
            .as_ref()
            .ok_or(StateError::InvalidIdentity)?;
        let private_key = stored
            .private_key_pem
            .as_ref()
            .ok_or(StateError::InvalidIdentity)?;
        let fingerprint = hex::encode(tls::validate_identity(
            certificate.as_bytes(),
            private_key.as_bytes(),
        )?);
        state::write_json(state_dir, &path, &stored, true)?;
        update_cached_access(state_dir, |access| {
            if access.fingerprint.is_some() {
                access.fingerprint = Some(fingerprint);
            }
        })
    }

    fn load(
        state_dir: &Path,
        configured_tls: Option<ConfiguredTls>,
        use_tls: bool,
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
                let created = StoredIdentity::generate(use_tls)?;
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
            Some((material, pin)) => (Some(material), pin),
            None if !use_tls => (None, None),
            None => {
                if stored.certificate_pem.is_none() && stored.private_key_pem.is_none() {
                    // 明文首装切回 TLS：保留节点 ID 和令牌，只补生成证书。
                    stored.generate_certificate()?;
                    state::write_json(state_dir, &path, &stored, true)?;
                }
                let (Some(cert), Some(key)) =
                    (stored.certificate_pem.take(), stored.private_key_pem.take())
                else {
                    return Err(StateError::InvalidIdentity);
                };
                let material = TlsMaterial {
                    certificate: Zeroizing::new(cert.into_bytes()),
                    private_key: Zeroizing::new(key.into_bytes()),
                };
                let digest = material.validate()?;
                (Some(material), Some(hex::encode(digest)))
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
        let key = self.tls.as_ref().map(|tls| tls.private_key.clone());
        move |line| {
            let mut filtered = line.replace(token.as_str(), "[REDACTED]");
            if let Some(key) = &key
                && let Ok(pem) = std::str::from_utf8(key)
            {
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
        let scheme = if self.tls.is_some() { "https" } else { "http" };
        access::endpoint_uri(endpoint)
            .filter(|uri| uri.scheme_str() == Some(scheme))
            .ok_or(StateError::InvalidEndpoint)?;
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

    pub(crate) fn server_config(&self) -> Result<Option<rustls::ServerConfig>, StateError> {
        self.tls
            .as_ref()
            .map(|material| {
                tls::server_config(&material.certificate, &material.private_key)
                    .map(|(config, _)| config)
            })
            .transpose()
    }
}

fn update_cached_access(
    state_dir: &Path,
    update: impl FnOnce(&mut crate::AccessInfo),
) -> Result<(), StateError> {
    let path = state_dir.join(crate::CONNECTION_INFO_FILE);
    match state::private_file(&path) {
        Ok(()) => (),
        Err(StateError::Io(error)) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    }
    let mut access = AccessInfo::read(&path)?;
    update(&mut access);
    state::write_json(state_dir, &path, &access, true)
}

impl TlsMaterial {
    fn validate(&self) -> Result<[u8; 32], StateError> {
        tls::validate_identity(&self.certificate, &self.private_key)
    }
}

impl StoredIdentity {
    fn generate(use_tls: bool) -> Result<Self, StateError> {
        let mut node_id = [0u8; 16];
        let mut token = Zeroizing::new([0u8; 32]);
        getrandom::fill(&mut node_id).map_err(|_| StateError::Random)?;
        getrandom::fill(&mut *token).map_err(|_| StateError::Random)?;
        let mut stored = Self {
            node_id: hex::encode(node_id),
            token: URL_SAFE_NO_PAD.encode(token.as_slice()),
            certificate_pem: None,
            private_key_pem: None,
        };
        if use_tls {
            stored.generate_certificate()?;
        }
        Ok(stored)
    }

    fn generate_certificate(&mut self) -> Result<(), StateError> {
        let rcgen::CertifiedKey { cert, signing_key } = rcgen::generate_simple_self_signed(vec![
            "localhost".into(),
            "127.0.0.1".into(),
            "::1".into(),
        ])
        .map_err(|_| StateError::GenerateCertificate)?;
        let certificate = cert.pem();
        let private_key = signing_key.serialize_pem();
        if let Some(mut old) = self.certificate_pem.replace(certificate) {
            use zeroize::Zeroize;
            old.zeroize();
        }
        if let Some(mut old) = self.private_key_pem.replace(private_key) {
            use zeroize::Zeroize;
            old.zeroize();
        }
        Ok(())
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
