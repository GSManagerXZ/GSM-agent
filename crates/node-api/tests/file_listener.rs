use gsm_node_api::{
    AccessInfo, Backend, ConfiguredTls, Connection, FileTransfer, Identity, TransferBody,
    TransferDownload, TransferGrant, proto, serve,
};
use std::{net::SocketAddr, sync::Arc, time::Duration};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::oneshot,
    time::timeout,
};
use tonic::{Code, Status};

const ID: &str = "0123456789abcdef0123456789abcdef";
const KEY: &str = "abcdef0123456789abcdef0123456789";
const BODY: &str = "node file evidence";

struct BackendFixture(String);

#[tonic::async_trait]
impl Backend for BackendFixture {
    fn node_info(&self) -> Result<proto::NodeInfo, Status> {
        Ok(proto::NodeInfo::default())
    }
    async fn capabilities(&self) -> Result<proto::CapabilityList, Status> {
        Ok(proto::CapabilityList::default())
    }
    async fn invoke(&self, _: proto::InvokeRequest) -> Result<proto::InvokeReply, Status> {
        Err(Status::unimplemented("fixture"))
    }
    fn file_transfer(&self) -> Option<&dyn FileTransfer> {
        Some(self)
    }
}

#[tonic::async_trait]
impl FileTransfer for BackendFixture {
    fn endpoint(&self) -> &str {
        &self.0
    }
    fn ready(&self) -> bool {
        true
    }
    async fn create(&self, req: proto::CreateTransferRequest) -> Result<TransferGrant, Status> {
        assert_eq!(req.max_bytes_per_second, Some(u64::MAX));
        Ok(TransferGrant {
            id: ID.into(),
            ticket: KEY.into(),
            expires_at_unix_seconds: 2_000_000_000,
        })
    }
    async fn status(&self, _: proto::TransferQuery) -> Result<proto::TransferStatus, Status> {
        Ok(proto::TransferStatus::default())
    }
    async fn download(&self, id: String, key: String) -> Result<TransferDownload, Status> {
        if id != ID || key != KEY {
            return Err(Status::not_found("invalid fixture key"));
        }
        Ok(TransferDownload {
            body: TransferBody::from(BODY),
            size: BODY.len() as u64,
            name: "normal.txt".into(),
        })
    }
    async fn upload(
        &self,
        _: String,
        _: String,
        _: Option<u64>,
        _: TransferBody,
    ) -> Result<(), Status> {
        Err(Status::unimplemented("fixture"))
    }
}

#[tokio::test]
async fn https_files_share_one_listener_without_exposing_plaintext_or_http1_grpc() {
    timeout(Duration::from_secs(20), mixed_transport())
        .await
        .unwrap();
}

async fn mixed_transport() {
    let tls_state = tempfile::tempdir().unwrap();
    let plain_state = tempfile::tempdir().unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        for dir in [&tls_state, &plain_state] {
            std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        }
    }
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let endpoint = format!("https://{addr}");
    let issued = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
    let cert = tls_state.path().join("certificate.pem");
    let key = tls_state.path().join("key.pem");
    std::fs::write(&cert, issued.cert.pem()).unwrap();
    std::fs::write(&key, issued.signing_key.serialize_pem()).unwrap();
    let identity = Identity::load_or_create(
        tls_state.path(),
        Some(ConfiguredTls {
            cert_path: cert,
            key_path: key,
            publish_fingerprint: true,
        }),
    )
    .unwrap();
    identity
        .publish_access(tls_state.path(), &endpoint)
        .unwrap();
    let access = AccessInfo::from_state(tls_state.path()).unwrap();
    let (stop, stopped) = oneshot::channel();
    let server = tokio::spawn(serve(
        listener,
        identity,
        BackendFixture(endpoint.clone()),
        async {
            let _ = stopped.await;
        },
    ));

    let connection = Connection::connect(&access).await.unwrap();
    let mut transfer =
        proto::file_transfer_service_client::FileTransferServiceClient::new(connection.channel());
    assert_eq!(
        transfer
            .create_transfer(proto::CreateTransferRequest::default())
            .await
            .unwrap_err()
            .code(),
        Code::Unauthenticated
    );
    let mut req = tonic::Request::new(proto::CreateTransferRequest {
        request_id: "fixture".into(),
        direction: 2,
        path: "/fixture-private-source".into(),
        max_bytes_per_second: Some(u64::MAX),
        overwrite: false,
    });
    req.metadata_mut().insert(
        "authorization",
        format!("Bearer {}", access.token).parse().unwrap(),
    );
    let grant = transfer.create_transfer(req).await.unwrap().into_inner();
    let path = grant.https_url.strip_prefix(&endpoint).unwrap();
    assert_eq!(path, format!("/gsm/file-transfer/{ID}/{KEY}"));
    assert!(!grant.https_url.contains("fixture-private-source"));

    let mut roots = rustls::RootCertStore::empty();
    roots.add(issued.cert.der().clone()).unwrap();
    let mut tls = rustls::ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .unwrap()
    .with_root_certificates(roots)
    .with_no_client_auth();
    tls.alpn_protocols = vec![b"http/1.1".to_vec()];
    let dialer = tokio_rustls::TlsConnector::from(Arc::new(tls));
    let http = http1(&dialer, addr, "GET", path).await;
    assert!(http.starts_with("HTTP/1.1 200 ") && http.ends_with(BODY));
    assert!(http.contains("access-control-allow-origin: *"));
    assert!(http.contains("content-disposition: attachment;"));
    assert!(
        http1(&dialer, addr, "OPTIONS", path)
            .await
            .contains("access-control-allow-methods: GET, PUT")
    );
    assert!(
        http1(&dialer, addr, "GET", &format!("{path}?rate=0"))
            .await
            .starts_with("HTTP/1.1 404 ")
    );
    assert!(
        http1(
            &dialer,
            addr,
            "POST",
            "/gsm.agent.v1.FileTransferService/CreateTransfer"
        )
        .await
        .starts_with("HTTP/1.1 505 ")
    );
    drop(transfer);
    drop(connection);
    stop.send(()).unwrap();
    server.await.unwrap().unwrap();

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let plain_addr = listener.local_addr().unwrap();
    let plain = format!("http://{plain_addr}");
    let identity = Identity::load_or_create_plaintext(plain_state.path()).unwrap();
    identity.publish_access(plain_state.path(), &plain).unwrap();
    let access = AccessInfo::from_state(plain_state.path()).unwrap();
    let (stop, stopped) = oneshot::channel();
    let server = tokio::spawn(serve(
        listener,
        identity,
        BackendFixture(plain.clone()),
        async {
            let _ = stopped.await;
        },
    ));
    let connection = Connection::connect(&access).await.unwrap();
    let mut req = tonic::Request::new(proto::CreateTransferRequest {
        request_id: "fixture-plain".into(),
        direction: 2,
        path: "/fixture-private-source".into(),
        max_bytes_per_second: Some(u64::MAX),
        overwrite: false,
    });
    req.metadata_mut().insert(
        "authorization",
        format!("Bearer {}", access.token).parse().unwrap(),
    );
    let mut transfer =
        proto::file_transfer_service_client::FileTransferServiceClient::new(connection.channel());
    let grant = transfer.create_transfer(req).await.unwrap().into_inner();
    let path = grant.https_url.strip_prefix(&plain).unwrap();
    assert_eq!(path, format!("/gsm/file-transfer/{ID}/{KEY}"));
    drop(transfer);
    let response = plain_http1(plain_addr, "GET", path).await;
    assert!(response.starts_with("HTTP/1.1 200 ") && response.ends_with(BODY));
    assert!(response.contains("access-control-allow-origin: *"));
    assert!(
        plain_http1(plain_addr, "OPTIONS", path)
            .await
            .contains("access-control-allow-methods: GET, PUT")
    );
    assert!(
        plain_http1(
            plain_addr,
            "POST",
            "/gsm.agent.v1.FileTransferService/CreateTransfer"
        )
        .await
        .starts_with("HTTP/1.1 505 ")
    );
    drop(connection);
    stop.send(()).unwrap();
    server.await.unwrap().unwrap();
}

async fn plain_http1(addr: SocketAddr, method: &str, path: &str) -> String {
    let mut socket = TcpStream::connect(addr).await.unwrap();
    socket.write_all(format!("{method} {path} HTTP/1.1\r\nHost: localhost\r\nOrigin: http://127.0.0.1:43210\r\nConnection: close\r\nContent-Length: 0\r\n\r\n").as_bytes()).await.unwrap();
    let mut bytes = String::new();
    socket.read_to_string(&mut bytes).await.unwrap();
    bytes
}

async fn http1(
    dialer: &tokio_rustls::TlsConnector,
    addr: SocketAddr,
    method: &str,
    path: &str,
) -> String {
    let mut socket = dialer
        .connect(
            "localhost".try_into().unwrap(),
            TcpStream::connect(addr).await.unwrap(),
        )
        .await
        .unwrap();
    socket.write_all(format!("{method} {path} HTTP/1.1\r\nHost: localhost\r\nOrigin: http://127.0.0.1:43210\r\nConnection: close\r\nContent-Length: 0\r\n\r\n").as_bytes()).await.unwrap();
    let mut bytes = String::new();
    socket.read_to_string(&mut bytes).await.unwrap();
    bytes
}
