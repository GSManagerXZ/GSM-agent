//! 只向本次签票的节点发一次 GET。直接握手，不读取环境代理，也不跟随重定向。
use super::{fs_error, unavailable, valid_key};
use gsm_plugin_sdk::CallError;
use http_body_util::{BodyExt, Empty};
use hyper::{Request, Uri, body::Bytes, client::conn::http1, header};
use hyper_util::rt::TokioIo;
use rustls::{
    CertificateError, ClientConfig, DigitallySignedStruct, SignatureScheme,
    client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier},
    crypto::{self, WebPkiSupportedAlgorithms},
    pki_types::{CertificateDer, ServerName, UnixTime},
};
use rustls_platform_verifier::BuilderVerifierExt;
use sha2::{Digest, Sha256};
use std::{io::Write, sync::Arc, time::Duration};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    net::TcpStream,
    time::timeout,
};

// 与节点接入相同：固定叶证书摘要后仍验证 TLS 握手签名，避免只比对公开证书。
#[derive(Debug)]
struct Pin([u8; 32], WebPkiSupportedAlgorithms);
impl ServerCertVerifier for Pin {
    fn verify_server_cert(
        &self,
        cert: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        _: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        if Sha256::digest(cert.as_ref())[..] == self.0 {
            Ok(ServerCertVerified::assertion())
        } else {
            Err(CertificateError::ApplicationVerificationFailure.into())
        }
    }
    fn verify_tls12_signature(
        &self,
        msg: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        crypto::verify_tls12_signature(msg, cert, dss, &self.1)
    }
    fn verify_tls13_signature(
        &self,
        msg: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        crypto::verify_tls13_signature(msg, cert, dss, &self.1)
    }
    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.1.supported_schemes()
    }
}

pub(super) struct Endpoint {
    uri: Uri,
    pin: Option<[u8; 32]>,
}

impl Endpoint {
    pub(super) fn parse(url: &str, pin: Option<&str>) -> Result<Self, CallError> {
        let bad = || CallError::invalid("源节点传输地址格式无效，请核对登记和票据");
        if url.len() > 4096 || url.contains(['#', '@', '?', '\\']) {
            return Err(bad());
        }
        let uri: Uri = url.parse().map_err(|_| bad())?;
        let authority = uri.authority().ok_or_else(bad)?;
        let host = uri.host().ok_or_else(bad)?;
        if authority.as_str() != host && uri.port_u16().is_none_or(|port| port == 0) {
            return Err(bad());
        }
        let (id, token) = uri
            .path()
            .strip_prefix("/gsm/file-transfer/")
            .and_then(|s| s.split_once('/'))
            .ok_or_else(bad)?;
        if !valid_key(id)
            || !valid_key(token)
            || uri.host().is_none_or(str::is_empty)
            || !matches!(uri.scheme_str(), Some("http" | "https"))
        {
            return Err(bad());
        }
        let pin = pin
            .filter(|s| !s.is_empty())
            .map(|value| {
                let mut digest = [0; 32];
                if uri.scheme_str() != Some("https")
                    || hex::decode_to_slice(value, &mut digest).is_err()
                {
                    return Err(CallError::invalid(
                        "证书指纹或传输协议不符，请重新核对源节点",
                    ));
                }
                Ok(digest)
            })
            .transpose()?;
        Ok(Self { uri, pin })
    }

    pub(super) async fn get(&self, size: u64, sink: &mut impl Write) -> Result<(), CallError> {
        let secure = self.uri.scheme_str() == Some("https");
        let host = self.uri.host().unwrap().trim_matches(['[', ']']);
        let port = self.uri.port_u16().unwrap_or(if secure { 443 } else { 80 });
        let stream = timeout(Duration::from_secs(10), TcpStream::connect((host, port)))
            .await
            .map_err(|_| unavailable("连接源节点超时，请检查网络后重试"))?
            .map_err(|e| {
                unavailable(&format!("连接源节点失败，请核对对外主机和端口后重试：{e}"))
            })?;
        if !secure {
            return self.receive(stream, size, sink).await;
        }
        #[allow(deprecated, reason = "与节点 TLS 服务共用现有 ring 提供方")]
        let provider = Arc::new(crypto::ring::default_provider());
        let fail = |_| unavailable("初始化源节点证书校验失败，请检查系统信任证书后重试");
        let builder = ClientConfig::builder_with_provider(provider.clone())
            .with_safe_default_protocol_versions()
            .map_err(fail)?;
        let config = match self.pin {
            Some(pin) => builder
                .dangerous()
                .with_custom_certificate_verifier(Arc::new(Pin(
                    pin,
                    provider.signature_verification_algorithms,
                )))
                .with_no_client_auth(),
            None => builder
                .with_platform_verifier()
                .map_err(fail)?
                .with_no_client_auth(),
        };
        let server = ServerName::try_from(host.to_owned())
            .map_err(|_| CallError::invalid("源节点 TLS 主机名无效，请重新核对"))?;
        let stream = timeout(
            Duration::from_secs(10),
            tokio_rustls::TlsConnector::from(Arc::new(config)).connect(server, stream),
        )
        .await
        .map_err(|_| unavailable("源节点 TLS 握手超时，请检查网络后重试"))?
        .map_err(|_| unavailable("源节点 TLS 握手失败，请核对登记证书指纹或系统信任证书后重试"))?;
        self.receive(stream, size, sink).await
    }

    async fn receive(
        &self,
        stream: impl AsyncRead + AsyncWrite + Unpin,
        size: u64,
        sink: &mut impl Write,
    ) -> Result<(), CallError> {
        let interrupted =
            || unavailable("源传输连接中断或 HTTP 响应不完整，未发布，请检查网络后重新克隆");
        let (mut client, conn) = http1::handshake(TokioIo::new(stream))
            .await
            .map_err(|_| interrupted())?;
        let request = Request::get(self.uri.path())
            .header(header::HOST, self.uri.authority().unwrap().as_str())
            .header(header::CONNECTION, "close")
            .body(Empty::<Bytes>::new())
            .map_err(|_| CallError::invalid("传输请求头无效，请核对源节点登记"))?;
        let reading = async {
            let response = timeout(Duration::from_secs(15), client.send_request(request))
                .await
                .map_err(|_| unavailable("源节点未及时响应，请核对连接和票据后重试"))?
                .map_err(|_| interrupted())?;
            if response.status() != 200 {
                return Err(unavailable(&format!(
                    "源节点传输返回 HTTP {}，不跟随重定向，请核对地址和票据后重试",
                    response.status().as_u16()
                )));
            }
            let headers = response.headers();
            if headers.contains_key(header::TRANSFER_ENCODING)
                || headers.contains_key(header::CONTENT_ENCODING)
                || headers
                    .get(header::CONTENT_LENGTH)
                    .and_then(|n| n.to_str().ok())
                    .and_then(|s| s.parse::<u64>().ok())
                    != Some(size)
            {
                return Err(CallError::invalid(
                    "源节点传输编码或长度与回执不符，已拒绝导入",
                ));
            }
            let mut body = response.into_body();
            let mut left = size;
            while let Some(next) = timeout(Duration::from_secs(30), body.frame())
                .await
                .map_err(|_| unavailable("读取源节点正文超时，未发布，请检查网络后重新克隆"))?
            {
                let data = next
                    .map_err(|_| interrupted())?
                    .into_data()
                    .map_err(|_| interrupted())?;
                left = left
                    .checked_sub(data.len() as u64)
                    .ok_or_else(interrupted)?;
                sink.write_all(&data).map_err(fs_error)?;
            }
            if left != 0 {
                return Err(interrupted());
            }
            Ok(())
        };
        // 连接驱动与读取同生共灭；取消、断网或超时均直接关闭，不残留后台下载。
        tokio::pin!(reading);
        tokio::select! {
            result = &mut reading => result,
            _ = conn => reading.await,
        }
    }
}
