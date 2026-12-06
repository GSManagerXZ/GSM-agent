use std::{io::Cursor, sync::Arc};

use rustls::{
    CertificateError, ClientConfig, DigitallySignedStruct, ServerConfig, SignatureScheme,
    client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier},
    crypto::{self, WebPkiSupportedAlgorithms},
    pki_types::{CertificateDer, ServerName, UnixTime},
};
use rustls_platform_verifier::BuilderVerifierExt;
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

use crate::StateError;

#[derive(Debug)]
struct PinnedCertificate {
    digest: [u8; 32],
    algorithms: WebPkiSupportedAlgorithms,
}

impl ServerCertVerifier for PinnedCertificate {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        _: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        let peer: [u8; 32] = Sha256::digest(end_entity.as_ref()).into();
        if bool::from(peer.ct_eq(&self.digest)) {
            Ok(ServerCertVerified::assertion())
        } else {
            Err(CertificateError::ApplicationVerificationFailure.into())
        }
    }

    // 指纹匹配仍不足以证明对端持有私钥；必须验证握手签名。
    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        crypto::verify_tls12_signature(message, cert, dss, &self.algorithms)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        crypto::verify_tls13_signature(message, cert, dss, &self.algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.algorithms.supported_schemes()
    }
}

#[allow(
    deprecated,
    reason = "R1 uses ring for TLS 1.2/1.3; post-quantum key exchange is not required"
)]
fn tls_provider() -> Arc<crypto::CryptoProvider> {
    Arc::new(crypto::ring::default_provider())
}

pub(crate) fn client_config(pin: Option<[u8; 32]>) -> Result<ClientConfig, rustls::Error> {
    let provider = tls_provider();
    let builder = ClientConfig::builder_with_provider(provider.clone())
        .with_safe_default_protocol_versions()?;
    let mut config = if let Some(digest) = pin {
        builder
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(PinnedCertificate {
                digest,
                algorithms: provider.signature_verification_algorithms,
            }))
            .with_no_client_auth()
    } else {
        builder.with_platform_verifier()?.with_no_client_auth()
    };
    config.alpn_protocols = vec![b"h2".to_vec()];
    Ok(config)
}

pub(crate) fn server_config(
    cert: &[u8],
    key: &[u8],
) -> Result<(ServerConfig, [u8; 32]), StateError> {
    let fail = |_| StateError::InvalidIdentity;
    let certificates = rustls_pemfile::certs(&mut Cursor::new(cert))
        .collect::<Result<Vec<_>, _>>()
        .map_err(fail)?;
    let digest = Sha256::digest(
        certificates
            .first()
            .ok_or(StateError::InvalidIdentity)?
            .as_ref(),
    )
    .into();
    let mut reader = Cursor::new(key);
    let private_key = rustls_pemfile::private_key(&mut reader)
        .map_err(fail)?
        .ok_or(StateError::InvalidIdentity)?;
    if rustls_pemfile::private_key(&mut reader)
        .map_err(fail)?
        .is_some()
    {
        return Err(StateError::InvalidIdentity);
    }
    let config = ServerConfig::builder_with_provider(tls_provider())
        .with_safe_default_protocol_versions()
        .map_err(|_| StateError::InvalidIdentity)?
        .with_no_client_auth()
        .with_single_cert(certificates, private_key)
        .map_err(|_| StateError::InvalidIdentity)?;
    Ok((config, digest))
}

pub(crate) fn validate_identity(cert: &[u8], key: &[u8]) -> Result<[u8; 32], StateError> {
    server_config(cert, key).map(|(_, digest)| digest)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustls::{server::ResolvesServerCert, sign::CertifiedKey};
    use tokio_rustls::{TlsAcceptor, TlsConnector};

    #[derive(Debug)]
    struct FixedCertificate(Arc<CertifiedKey>);

    impl ResolvesServerCert for FixedCertificate {
        fn resolve(&self, _: rustls::server::ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
            Some(self.0.clone())
        }
    }

    #[tokio::test]
    async fn matching_certificate_without_private_key_cannot_connect() {
        let provider = tls_provider();
        let issued = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
        let certificate = issued.cert.der().clone();
        let pin: [u8; 32] = Sha256::digest(certificate.as_ref()).into();
        let wrong_key = rcgen::KeyPair::generate().unwrap();
        for version in [&rustls::version::TLS12, &rustls::version::TLS13] {
            for (key, expected) in [(&issued.signing_key, true), (&wrong_key, false)] {
                let der = rustls::pki_types::PrivatePkcs8KeyDer::from(key.serialize_der());
                let signing_key = provider.key_provider.load_private_key(der.into()).unwrap();
                // 仅在测试中绕过服务端配置期的密钥配对检查，验证客户端独立校验握手签名。
                let certified_key = CertifiedKey::new(vec![certificate.clone()], signing_key);
                let mut server = ServerConfig::builder_with_provider(provider.clone())
                    .with_protocol_versions(&[version])
                    .unwrap()
                    .with_no_client_auth()
                    .with_cert_resolver(Arc::new(FixedCertificate(Arc::new(certified_key))));
                server.alpn_protocols = vec![b"h2".to_vec()];
                let acceptor = TlsAcceptor::from(Arc::new(server));
                let dialer = TlsConnector::from(Arc::new(client_config(Some(pin)).unwrap()));
                let (client_io, server_io) = tokio::io::duplex(8192);
                let dial = dialer.connect(ServerName::try_from("localhost").unwrap(), client_io);
                let (client, _) = tokio::join!(dial, acceptor.accept(server_io));
                assert_eq!(client.is_ok(), expected, "{version:?}");
            }
        }
    }
}
