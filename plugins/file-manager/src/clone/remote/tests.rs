use super::*;
use gsm_plugin_sdk::CallCode;
use std::{
    fs,
    sync::{Arc, Barrier},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
};

struct Fixture {
    dir: tempfile::TempDir,
    manager: Arc<Manager>,
    generation: String,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let node = Uuid::new_v4();
        #[cfg(windows)]
        let access = Access::for_node(&node.to_string()).unwrap();
        #[cfg(target_os = "linux")]
        let access = Access::test_executor(dir.path()).unwrap();
        let generation = access.generation().unwrap();
        Self {
            dir,
            manager: Arc::new(Manager::new(access, node)),
            generation,
        }
    }
    fn target(&self) -> String {
        self.dir.path().join("target").to_str().unwrap().to_owned()
    }
    fn source(&self) -> Value {
        let game = self.dir.path().join("game");
        fs::create_dir_all(game.join("empty")).unwrap();
        fs::create_dir_all(game.join(".gsm-mc-saves")).unwrap();
        fs::create_dir_all(game.join("sub/.gsm-game-backups")).unwrap();
        fs::create_dir_all(game.join(".gsm-game-backups")).unwrap();
        fs::write(game.join("sub/数据.bin"), [255, 0, 1, 13, 10]).unwrap();
        #[cfg(target_os = "linux")]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(
                game.join("sub/数据.bin"),
                fs::Permissions::from_mode(0o6750),
            )
            .unwrap();
        }
        fs::write(game.join("x".repeat(120)), [1; 1024]).unwrap();
        let binding = self
            .manager
            .access()
            .bind_directory(game.to_str().unwrap(), &self.generation, false, true)
            .unwrap();
        json!({"nodeId":self.manager.node(),"generation":self.generation,"source":game,"sourceView":"host","expectedSourceProof":binding.proof,"excludeTopLevel":[".gsm-mc-saves"]})
    }
    fn input(&self, source: Uuid, body: &[u8]) -> Value {
        let parent = self
            .manager
            .access()
            .bind_directory(
                self.dir.path().to_str().unwrap(),
                &self.generation,
                false,
                true,
            )
            .unwrap();
        json!({"nodeId":self.manager.node(),"generation":self.generation,"sourceNodeId":source,"target":self.target(),"targetView":"host","parentProof":parent.proof,"size":body.len(),"sha256":hex::encode(Sha256::digest(body))})
    }
    fn clean(&self) {
        let mut names: Vec<_> = fs::read_dir(self.dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        if cfg!(target_os = "linux") {
            assert_eq!(
                fs::read_dir(self.dir.path().join(".stage"))
                    .unwrap()
                    .count(),
                0
            );
            names.retain(|n| n != ".stage");
        }
        assert!(names.is_empty(), "残留：{names:?}");
    }
    async fn call(&self, action: &str, input: Value, ctx: TaskContext) -> Result<Value, CallError> {
        self.manager
            .handle(
                Call {
                    request_id: Uuid::new_v4().to_string(),
                    action: action.into(),
                    input: response(input),
                },
                ctx,
            )
            .await
            .map(Value::Object)
    }
    async fn serve(&self, mut req: Value, status: u16, body: Vec<u8>) -> Result<Value, CallError> {
        let (url, job) = http_response(status, req["size"].as_u64().unwrap(), body).await;
        let key = Uuid::new_v4().to_string();
        self.manager
            .remote
            .urls
            .lock()
            .unwrap()
            .insert(key.clone(), (Instant::now() + Duration::from_secs(90), url));
        req["inputRef"] = json!(key);
        let result = self.call(IMPORT, req, context()).await;
        job.await.unwrap();
        result
    }
}

fn context() -> TaskContext {
    TaskContext::cancellation_signal_for_test().0
}

async fn http_response(
    code: u16,
    len: u64,
    body: Vec<u8>,
) -> (String, tokio::task::JoinHandle<()>) {
    let socket = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!(
        "http://{}/gsm/file-transfer/{}/{}",
        socket.local_addr().unwrap(),
        "a".repeat(32),
        "b".repeat(32)
    );
    let job = tokio::spawn(async move {
        let (mut stream, _) = tokio::time::timeout(Duration::from_secs(8), socket.accept())
            .await
            .unwrap()
            .unwrap();
        let mut request = vec![];
        while !request.ends_with(b"\r\n\r\n") {
            request.push(stream.read_u8().await.unwrap());
        }
        let request = String::from_utf8(request).unwrap().to_lowercase();
        assert!(request.starts_with("get /gsm/file-transfer/"));
        assert!(!request.contains("authorization") && !request.contains("cookie"));
        let header =
            format!("HTTP/1.1 {code} reply\r\nContent-Length: {len}\r\nConnection: close\r\n\r\n");
        stream.write_all(header.as_bytes()).await.unwrap();
        stream.write_all(&body).await.unwrap();
    });
    (url, job)
}

#[tokio::test]
async fn probe_reads_real_node_and_nonce_and_rejects_redirects() {
    let source = Fixture::new();
    let target = Fixture::new();
    let nonce = Uuid::new_v4().simple().to_string();
    let path = format!("{PROBE_PREFIX}{nonce}");
    let (size, _, mut body) = take(&source.manager, &path, &source.generation).unwrap();
    let mut data = vec![];
    body.read_to_end(&mut data).unwrap();
    for (status, expected, valid) in [
        (200, source.manager.node(), true),
        (200, Uuid::new_v4(), false),
        (302, source.manager.node(), false),
    ] {
        let (url, job) = http_response(status, size, data.clone()).await;
        let r=target.call(PROBE,json!({"nodeId":target.manager.node(),"sourceNodeId":expected,"nonce":nonce,"url":url}),context()).await;
        job.await.unwrap();
        if valid {
            assert_eq!(r.map_err(|e| e.message).unwrap()["reachable"], true);
        } else {
            assert!(!r.unwrap_err().message.contains(&"b".repeat(32)));
        }
    }
    assert!(take(&source.manager, &path, "old").is_err());
    assert!(inspect(&source.manager, "gsm-clone-probe:wrong").is_err());
}

#[tokio::test]
async fn export_rejects_wrong_authority_and_only_one_reader_can_claim() {
    let f = Fixture::new();
    let mut req = f.source();
    for (field, value) in [
        ("nodeId", json!(Uuid::new_v4())),
        ("generation", json!("old")),
        ("expectedSourceProof", json!({"identity":"old","birth":"1"})),
        ("excludeTopLevel", json!(["../escape"])),
    ] {
        let mut bad = req.clone();
        bad[field] = value;
        assert!(f.call(EXPORT, bad, context()).await.is_err());
    }
    let (ctx, signal) = TaskContext::cancellation_signal_for_test();
    signal.send(true).unwrap();
    assert!(matches!(
        f.call(EXPORT, req.clone(), ctx).await.unwrap_err().code,
        CallCode::Cancelled
    ));
    req["excludeTopLevel"] = json!([]);
    let receipt = f
        .call(EXPORT, req, context())
        .await
        .map_err(|e| e.message)
        .unwrap();
    assert_eq!(receipt["entries"], 5);
    let path = receipt["transferPath"].as_str().unwrap();
    let start = Barrier::new(2);
    std::thread::scope(|threads| {
        let claim = || {
            start.wait();
            take(&f.manager, path, &f.generation).is_ok()
        };
        let a = threads.spawn(claim);
        let b = threads.spawn(claim);
        assert_ne!(a.join().unwrap(), b.join().unwrap());
    });
}

#[tokio::test]
async fn half_download_bad_hash_and_wrong_node_leave_no_target_then_full_transfer_succeeds() {
    let source = Fixture::new();
    let target = Fixture::new();
    let receipt = source
        .call(EXPORT, source.source(), context())
        .await
        .map_err(|e| e.message)
        .unwrap();
    assert_eq!(receipt["entries"], 4);
    assert_eq!(receipt["bytes"], 1029);
    let (size, _, mut reader) = take(
        &source.manager,
        receipt["transferPath"].as_str().unwrap(),
        &source.generation,
    )
    .unwrap();
    let mut data = vec![];
    reader.read_to_end(&mut data).unwrap();
    assert_eq!(size, data.len() as u64);
    assert_eq!(receipt["sha256"], hex::encode(Sha256::digest(&data)));
    assert_eq!(&data[257..262], b"ustar");
    let req = target.input(source.manager.node(), &data);
    let net = target
        .serve(req.clone(), 200, data[..data.len() / 2].to_vec())
        .await
        .unwrap_err();
    assert!(matches!(net.code, CallCode::Unavailable));
    target.clean();
    for (field, value) in [
        ("sha256", json!("0".repeat(64))),
        ("sourceNodeId", json!(Uuid::new_v4())),
    ] {
        let mut bad = req.clone();
        bad[field] = value;
        let fail = target.serve(bad, 200, data.clone()).await.unwrap_err();
        assert!(
            matches!(fail.code, CallCode::InvalidArgument),
            "{}",
            fail.message
        );
        target.clean();
    }
    let success = target
        .serve(req, 200, data)
        .await
        .map_err(|e| e.message)
        .unwrap();
    assert_eq!(success["target"]["canRemove"], true);
    assert_eq!(success["bytes"], 1029);
    let root = Path::new(&target.target()).to_path_buf();
    assert!(root.join("empty").is_dir());
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::MetadataExt;
        let cloned = fs::metadata(root.join("sub/数据.bin")).unwrap();
        assert_eq!(cloned.mode() & 0o7111, 0o110);
        let regular = fs::metadata(root.join("x".repeat(120))).unwrap();
        assert_eq!(regular.mode() & 0o7111, 0);
    }
    assert_eq!(
        fs::read(root.join("sub/数据.bin")).unwrap(),
        [255, 0, 1, 13, 10]
    );
    assert!(
        !root.join(".gsm-mc-saves").exists()
            && !root.join(".gsm-game-backups").exists()
            && !root.join("sub/.gsm-game-backups").exists()
    );
    assert_eq!(fs::read(root.join("x".repeat(120))).unwrap(), [1; 1024]);
}

#[tokio::test]
async fn cancellation_during_read_closes_tcp_and_cleans_without_publication() {
    let f = Fixture::new();
    let socket = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!(
        "http://{}/gsm/file-transfer/{}/{}",
        socket.local_addr().unwrap(),
        "a".repeat(32),
        "b".repeat(32)
    );
    let (ctx, signal) = TaskContext::cancellation_signal_for_test();
    let server = async {
        let (mut peer, _) = socket.accept().await.unwrap();
        let mut req = vec![];
        while !req.ends_with(b"\r\n\r\n") {
            req.push(peer.read_u8().await.unwrap());
        }
        peer.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 1536\r\n\r\npartial")
            .await
            .unwrap();
        signal.send(true).unwrap();
        assert!(peer.read_u8().await.is_err());
    };
    let mut input = f.input(Uuid::new_v4(), &[0; 1536]);
    f.manager.remote.urls.lock().unwrap().insert(
        "key".into(),
        (Instant::now() + Duration::from_secs(60), url),
    );
    input["inputRef"] = json!("key");
    let (closed, result) = tokio::join!(
        tokio::time::timeout(Duration::from_secs(8), server),
        f.call(IMPORT, input, ctx)
    );
    closed.unwrap();
    assert!(matches!(result.unwrap_err().code, CallCode::Cancelled));
    assert!(f.manager.remote.urls.lock().unwrap().is_empty());
    f.clean();
}

fn synthetic(source: Uuid, entries: &[(&str, tar::EntryType)]) -> Vec<u8> {
    let mut tar = tar::Builder::new(Vec::new());
    for (path, kind) in
        std::iter::once(("", tar::EntryType::Directory)).chain(entries.iter().copied())
    {
        let mut header = tar::Header::new_gnu();
        let name = if path.is_empty() {
            source.to_string()
        } else {
            format!("{source}/{path}")
        };
        header.as_mut_bytes()[..name.len()].copy_from_slice(name.as_bytes());
        header.set_size(0);
        header.set_mode(0o644);
        header.set_entry_type(kind);
        header.set_cksum();
        tar.append(&header, io::empty()).unwrap();
    }
    tar.into_inner().unwrap()
}

#[tokio::test]
async fn unsafe_or_conflicting_entries_abort_the_whole_unpublished_tree() {
    use tar::EntryType::{Directory, Link, Regular, Symlink};
    let f = Fixture::new();
    let source = Uuid::new_v4();
    let mut bad = vec![
        ("../escape", Regular),
        ("/absolute", Regular),
        ("C:/tmp", Regular),
        ("dir\\escape", Regular),
        ("dir/../x", Regular),
        ("dir", Directory),
        ("dir/link", Symlink),
        ("dir/link", Link),
        (".gsm-game-backups", Directory),
    ];
    if cfg!(windows) {
        bad.extend([
            ("Dir", Directory),
            ("nul.txt", Regular),
            ("dir/x:ads", Regular),
        ]);
    }
    for item in bad {
        let data = synthetic(source, &[("dir", Directory), ("dir/foo", Regular), item]);
        let result = f
            .serve(f.input(source, &data), 200, data)
            .await
            .unwrap_err();
        assert!(
            !matches!(result.code, CallCode::OutcomeUnknown),
            "{}",
            result.message
        );
        f.clean();
    }
    let mut bad_tail = synthetic(source, &[("dir", Directory)]);
    bad_tail.extend_from_slice(&[0; 512]);
    assert!(
        f.serve(f.input(source, &bad_tail), 200, bad_tail)
            .await
            .is_err()
    );
    f.clean();
    let data = synthetic(source, &[("dir", Directory), ("dir/a", Regular)]);
    f.serve(f.input(source, &data), 200, data)
        .await
        .map_err(|e| e.message)
        .unwrap();
    assert!(Path::new(&f.target()).join("dir/a").exists());
}

#[test]
fn concurrent_publication_is_exclusive_and_checks_parent_generation() {
    let f = Fixture::new();
    let access = f.manager.access().recursive();
    let input = f.input(Uuid::new_v4(), &[0; 1536]);
    let mut values = response(input);
    values.remove("parentProof");
    for bad in [
        json!(1536.5),
        json!(1u64 << 53),
        json!(1537),
        json!(-1536),
        json!("1536"),
    ] {
        values.insert("size".into(), bad);
        assert!(decode::<Import>(&values).is_err());
    }
    values.insert("size".into(), json!(1536.0));
    let request: Import = decode(&values).map_err(|e| e.message).unwrap();
    let (target, proof) = destination(&access, &request)
        .map_err(|e| e.message)
        .unwrap();
    let mut wrong = proof.clone();
    wrong.identity = "wrong".into();
    assert!(access.begin_import(&target, &f.generation, &wrong).is_err());
    assert!(access.begin_import(&target, "old", &proof).is_err());
    let a = access.begin_import(&target, &f.generation, &proof).unwrap();
    let b = access.begin_import(&target, &f.generation, &proof).unwrap();
    a.mkdir("one").unwrap();
    b.mkdir("two").unwrap();
    let barrier = Barrier::new(2);
    std::thread::scope(|s| {
        let run = |stage: gsm_file_access::DirectoryStage| {
            barrier.wait();
            stage.commit()
        };
        let first = s.spawn(move || run(a));
        let second = s.spawn(move || run(b));
        assert_ne!(
            first.join().unwrap().is_ok(),
            second.join().unwrap().is_ok()
        );
    });
    assert_eq!(fs::read_dir(f.target()).unwrap().count(), 1);
    assert!(destination(&access, &request).is_err());
    assert!(access.begin_import(&target, &f.generation, &proof).is_err());
    assert_eq!(fs::read_dir(f.target()).unwrap().count(), 1);
}

#[tokio::test]
async fn tls_checks_pin_before_transmitting_the_grant() {
    let cert = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
    let digest = hex::encode(Sha256::digest(cert.cert.der()));
    let key = rustls::pki_types::PrivatePkcs8KeyDer::from(cert.signing_key.serialize_der());
    #[allow(deprecated, reason = "测试与节点共用 ring 提供方")]
    let config = rustls::ServerConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .unwrap()
    .with_no_client_auth()
    .with_single_cert(vec![cert.cert.der().clone()], key.into())
    .unwrap();
    let accept = tokio_rustls::TlsAcceptor::from(Arc::new(config));
    for (pin, success) in [(&digest, true), (&"0".repeat(64), false)] {
        let socket = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!(
            "https://{}/gsm/file-transfer/{}/{}",
            socket.local_addr().unwrap(),
            "a".repeat(32),
            "b".repeat(32)
        );
        let endpoint = http::Endpoint::parse(&url, Some(pin))
            .map_err(|e| e.message)
            .unwrap();
        let server = async {
            let tls = accept.accept(socket.accept().await.unwrap().0).await;
            assert_eq!(tls.is_ok(), success);
            if let Ok(mut peer) = tls {
                let mut request = vec![];
                while !request.ends_with(b"\r\n\r\n") {
                    request.push(peer.read_u8().await.unwrap());
                }
                peer.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\n\r\ntest")
                    .await
                    .unwrap();
            }
        };
        let mut body = vec![];
        let (result, _) = tokio::join!(endpoint.get(4, &mut body), server);
        assert_eq!(result.is_ok(), success);
        assert_eq!(body == b"test", success);
    }
}

#[test]
fn only_scoped_transfer_urls_and_valid_tls_metadata_are_accepted() {
    let path = format!("/gsm/file-transfer/{}/{}", "d".repeat(32), "1".repeat(32));
    for origin in [
        "https://node.example:9001",
        "http://127.0.0.1:3333",
        "https://[::1]:443",
    ] {
        assert!(http::Endpoint::parse(&format!("{origin}{path}"), None).is_ok());
    }
    for url in [
        format!("ftp://host{path}"),
        format!("http://x@host{path}"),
        format!("http://host{path}?token=a"),
        format!("http://host{path}/.."),
        "https://host/other".into(),
    ] {
        assert!(http::Endpoint::parse(&url, None).is_err());
    }
    assert!(http::Endpoint::parse(&format!("https://host{path}"), Some(&"a".repeat(64))).is_ok());
    assert!(http::Endpoint::parse(&format!("https://host{path}"), Some("invalid")).is_err());
    assert!(http::Endpoint::parse(&format!("http://host{path}"), Some(&"a".repeat(64))).is_err());
}
