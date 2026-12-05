use std::{io, sync::Arc, time::Duration};

use http::Uri;
use hyper_util::rt::TokioIo;
use rustls::{CertificateError, pki_types::ServerName};
use thiserror::Error;
use tokio::{net::TcpStream, time::timeout};
use tokio_rustls::TlsConnector;
use tonic::{
    Request,
    metadata::{Ascii, MetadataValue},
    transport::{Channel, Endpoint},
};
use tower::service_fn;
use zeroize::Zeroizing;

use crate::{AccessInfo, access, tls};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(8);

#[derive(Debug, Error, PartialEq, Eq)]
pub enum ConnectError {
    #[error("节点接入地址必须使用 https:// 或 http://，不得含用户信息、路径或查询")]
    InvalidEndpoint,
    #[error("http:// 是明文连接，不可配置 TLS 证书指纹；请使用对应的接入地址")]
    FingerprintForPlaintext,
    #[error("证书指纹必须是 64 位 SHA-256 十六进制字符串")]
    InvalidFingerprint,
    #[error("节点令牌不是有效的 Bearer 凭据")]
    InvalidToken,
    #[error("节点 TLS 证书与接入信息中的 SHA-256 指纹不匹配")]
    CertificateMismatch,
    #[error("节点 TLS 握手失败，请检查证书信任、主机名或 HTTP/2 支持")]
    Tls,
    #[error("无法连接节点，请检查网络、节点地址和监听端口")]
    Transport,
}

#[derive(Clone)]
pub struct Connection {
    channel: Channel,
    authorization: MetadataValue<Ascii>,
}

impl Connection {
    pub async fn connect(info: &AccessInfo) -> Result<Self, ConnectError> {
        let origin = access::endpoint_uri(&info.endpoint).ok_or(ConnectError::InvalidEndpoint)?;
        let plaintext = origin.scheme_str() == Some("http");
        if plaintext && info.fingerprint.is_some() {
            return Err(ConnectError::FingerprintForPlaintext);
        }
        let pin = info.fingerprint.as_deref().map(parse_pin).transpose()?;
        if !access::valid_token(&info.token) {
            return Err(ConnectError::InvalidToken);
        }
        let bearer = Zeroizing::new(format!("Bearer {}", info.token));
        let mut authorization: MetadataValue<Ascii> =
            bearer.parse().map_err(|_| ConnectError::InvalidToken)?;
        authorization.set_sensitive(true);
        // 仅显式 http 地址使用 HTTP/2 明文；两个分支不会互相回退。
        let channel = if plaintext {
            Endpoint::from(origin)
                .connect_timeout(CONNECT_TIMEOUT)
                .connect()
                .await
                .map_err(|_| ConnectError::Transport)?
        } else {
            Self::connect_tls(origin, pin).await?
        };
        Ok(Self {
            channel,
            authorization,
        })
    }

    async fn connect_tls(origin: Uri, pin: Option<[u8; 32]>) -> Result<Channel, ConnectError> {
        let authority = origin.authority().ok_or(ConnectError::InvalidEndpoint)?;
        let host = authority.host();
        let host = host
            .strip_prefix('[')
            .and_then(|value| value.strip_suffix(']'))
            .unwrap_or(host);
        let server_name =
            ServerName::try_from(host.to_owned()).map_err(|_| ConnectError::InvalidEndpoint)?;
        let port = authority.port_u16().unwrap_or(443);
        let tls = TlsConnector::from(Arc::new(
            tls::client_config(pin).map_err(|_| ConnectError::Tls)?,
        ));
        let connector = service_fn(move |_: Uri| {
            let host = host_owned(&server_name);
            let server_name = server_name.clone();
            let tls = tls.clone();
            async move {
                let stream = timeout(CONNECT_TIMEOUT, TcpStream::connect((host.as_str(), port)))
                    .await
                    .map_err(|_| DialError::Transport)?
                    .map_err(|_| DialError::Transport)?;
                stream.set_nodelay(true).map_err(|_| DialError::Transport)?;
                let stream = timeout(CONNECT_TIMEOUT, tls.connect(server_name, stream))
                    .await
                    .map_err(|_| DialError::Tls)?
                    .map_err(|err| tls_failure(&err, pin.is_some()))?;
                if stream.get_ref().1.alpn_protocol() != Some(b"h2") {
                    return Err(DialError::Tls);
                }
                Ok::<_, DialError>(TokioIo::new(stream))
            }
        });
        // tonic 只用内部 URI 取连接；自定义 connector 始终返回已校验的 TLS 流。
        // origin 单独保持 HTTPS，确保 HTTP/2 的 :scheme 和 :authority 如实发送。
        let endpoint = Endpoint::from_shared(format!("http://{authority}"))
            .map_err(|_| ConnectError::InvalidEndpoint)?
            .origin(origin);
        endpoint
            .connect_with_connector(connector)
            .await
            .map_err(|err| {
                let mut error: &(dyn std::error::Error + 'static) = &err;
                loop {
                    if let Some(err) = error.downcast_ref::<DialError>() {
                        break match err {
                            DialError::CertificateMismatch => ConnectError::CertificateMismatch,
                            DialError::Tls => ConnectError::Tls,
                            DialError::Transport => ConnectError::Transport,
                        };
                    }
                    match error.source() {
                        Some(source) => error = source,
                        None => break ConnectError::Transport,
                    }
                }
            })
    }

    pub fn channel(&self) -> Channel {
        self.channel.clone()
    }

    pub fn authorize<T>(&self, request: &mut Request<T>) {
        request
            .metadata_mut()
            .insert("authorization", self.authorization.clone());
    }
}

#[derive(Debug, Error)]
enum DialError {
    #[error("证书指纹不匹配")]
    CertificateMismatch,
    #[error("TLS 握手失败")]
    Tls,
    #[error("TCP 连接失败")]
    Transport,
}

fn tls_failure(err: &io::Error, pinned: bool) -> DialError {
    if pinned
        && matches!(
            err.get_ref()
                .and_then(|value| value.downcast_ref::<rustls::Error>()),
            Some(rustls::Error::InvalidCertificate(
                CertificateError::ApplicationVerificationFailure
            ))
        )
    {
        return DialError::CertificateMismatch;
    }
    DialError::Tls
}

fn parse_pin(text: &str) -> Result<[u8; 32], ConnectError> {
    let mut digest = [0u8; 32];
    hex::decode_to_slice(text, &mut digest).map_err(|_| ConnectError::InvalidFingerprint)?;
    Ok(digest)
}

fn host_owned(server_name: &ServerName<'_>) -> String {
    server_name.to_str().into_owned()
}
