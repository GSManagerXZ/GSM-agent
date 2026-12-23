use super::*;
use crate::{install::Catalog, release::Release};
use std::{
    fs,
    net::{Ipv4Addr, TcpListener, UdpSocket},
    process::Stdio,
};

fn server(port: u16) -> Target {
    Target {
        target_id: "target".into(),
        name: "测试".into(),
        server_address: "127.0.0.1".into(),
        server_port: port,
        token: "fixture-{{.Envs.INVALID}}".into(),
        tls_mode: Trust::EncryptionOnly,
        server_name: String::new(),
        ca_pem: String::new(),
        expected_revision: None,
    }
}
fn map(rev: &str, key: &str, port: u16) -> Mapping {
    Mapping {
        target_id: "target".into(),
        tunnel_id: key.into(),
        target_revision: rev.into(),
        local_address: "127.0.0.1".into(),
        protocol: Protocol::Tcp,
        public_port: port,
        local_port: port,
    }
}
fn receipt(r: Result<Value, CallError>) -> Result<Value> {
    r.map_err(|e| anyhow::anyhow!(e.message))
}
fn fixture() -> Result<(tempfile::TempDir, Arc<Service>)> {
    let d = tempfile::tempdir()?;
    let s = Arc::new(Service::new(crate::store::directory(
        &d.path().canonicalize()?,
    )?));
    *s.store.lock().unwrap() = Store::open(&s.root)?;
    Ok((d, s))
}
fn port() -> Result<u16> {
    Ok(TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?
        .local_addr()?
        .port())
}

#[tokio::test]
async fn cancelled_or_bad_download_preserves_current_program() -> Result<()> {
    let (_d, s) = fixture()?;
    let (ctx, tx) = TaskContext::cancellation_signal_for_test();
    let release = Release {
        tag: "v1.0.0".into(),
        version: "1.0.0".into(),
        asset_id: "1".into(),
        release_id: "2".into(),
        asset: "frp".into(),
        size: 3,
        archive_sha256: "00".repeat(32),
    };
    let mut img = install::Image {
        release: release.clone(),
        instance: id(),
        sha256: String::new(),
    };
    let original = img.path(&s.root)?;
    fs::write(&original, b"old")?;
    let cat = Catalog {
        active: Some(img.clone()),
        ..Default::default()
    };
    cat.save(&s.root)?;
    assert!(install::stage(&s.root, b"bad", release).is_err());
    img.instance = id();
    let file = tempfile::NamedTempFile::new_in(&s.root)?;
    let path = file.path().to_owned();
    tx.send(true)?;
    assert!(matches!(
        s.publish(&ctx, cat, img, file).await,
        Err(CallError {
            code: CallCode::Cancelled,
            ..
        })
    ));
    assert!(!path.exists());
    assert_eq!(fs::read(&original)?, b"old");
    assert_eq!(
        Catalog::load(&s.root)?.active.unwrap().path(&s.root)?,
        original
    );
    Ok(())
}

#[test]
fn lost_reply_revision_and_takeover() -> Result<()> {
    let (_d, s) = fixture()?;
    let t = server(1234);
    let first = s.with(|st| st.save("r", t.clone()))?;
    assert!(!first.to_string().contains(&t.token));
    assert!(!first.to_string().contains(&t.server_address));
    assert!(Store::open(&s.root)?.is_none());
    s.store.lock().unwrap().take();
    let mut st = Store::open(&s.root)?.unwrap();
    assert_eq!(st.save("r", t.clone())?, first);
    assert!(st.save("r", server(2345)).is_err());
    let rev = first["revision"].as_str().unwrap();
    let mut changed = server(4321);
    changed.expected_revision = Some(rev.into());
    let next = st.save("new", changed.clone())?;
    assert!(
        st.change("stale", Change::Create(map(rev, "a", 1111)))
            .is_err()
    );
    changed.expected_revision = Some(next["revision"].as_str().unwrap().into());
    st.change(
        "active",
        Change::Create(map(
            changed.expected_revision.as_deref().unwrap(),
            "a",
            1111,
        )),
    )?;
    assert!(st.save("rebind", changed).is_err());
    assert_eq!(st.save("r", t)?, first);
    assert!(!st.list(None, None).to_string().contains("fixture-"));
    Ok(())
}

#[tokio::test]
async fn pending_delete_never_reopens_or_claims_upstream() -> Result<()> {
    let (_d, s) = fixture()?;
    let rev = s.with(|st| st.save("save", server(1234)))?;
    s.with(|st| {
        st.change(
            "start",
            Change::Create(map(rev["revision"].as_str().unwrap(), "a", 1111)),
        )?;
        let row = st.group("target").remove(0);
        st.change("delete", Change::Delete("a".into(), row.revision))
    })?;
    let lease = process::lease(&frp::lease_path(&s.root, "target"))?;
    s.store.lock().unwrap().take();
    s.maintain().await?;
    let row = s.with(|st| Ok(st.list(None, None)))?;
    assert_eq!(row["tunnels"][0]["enabled"], false);
    assert_eq!(row["tunnels"][0]["state"], "unknown");
    drop(lease);
    s.maintain().await?;
    let removed = s.with(|st| Ok(st.list(None, Some("a"))))?;
    assert_eq!(removed["deleted"][0]["requestId"], "delete");
    assert_eq!(removed["deleted"][0]["upstreamConfirmed"], false);
    Ok(())
}

#[tokio::test]
async fn concurrent_switches_use_revision_once() -> Result<()> {
    let (_d, s) = fixture()?;
    let row = s.with(|st| {
        let rev = st.save("save", server(1234))?;
        st.change(
            "create",
            Change::Create(map(rev["revision"].as_str().unwrap(), "a", 1111)),
        )?;
        Ok(st.group("target").remove(0))
    })?;
    let slot = s.slot("target");
    let held = slot.lock().await;
    let mut handles = vec![];
    for request in ["first", "second"] {
        let service = s.clone();
        let rev = row.revision.clone();
        handles.push(tokio::spawn(async move {
            service
                .change(request, Change::Switch("a".into(), rev, false))
                .await
                .is_ok()
        }));
    }
    tokio::task::yield_now().await;
    drop(held);
    assert_ne!(handles.remove(0).await?, handles.remove(0).await?);
    Ok(())
}

// 只接受已核对的官方回归夹具；这些版本/摘要仅用于测试，不进入发布程序。
fn archive(dir: &std::path::Path) -> Result<(Release, Vec<u8>)> {
    let (asset, sha) = if cfg!(windows) {
        (
            "frp_0.72.1_windows_amd64.zip",
            "a84999c49c57a6a984b294b569b4432529a526d3772e213da21eb8a2802f4e25",
        )
    } else {
        (
            "frp_0.72.1_linux_amd64.tar.gz",
            "2cd1ea94ad059d457d52a74a5346fa7807ed196187405e834f5547df20ee4394",
        )
    };
    let bytes = fs::read(dir.join(asset))?;
    Ok((
        Release {
            version: "0.72.1".into(),
            tag: "v0.72.1".into(),
            asset: asset.into(),
            asset_id: "1".into(),
            release_id: "1".into(),
            archive_sha256: sha.into(),
            size: bytes.len() as u64,
        },
        bytes,
    ))
}
#[tokio::test]
#[ignore = "需指定已核验的本机官方 FRP 夹具目录"]
async fn loopback_login_reload_conflict_recovery_update_uninstall() -> Result<()> {
    let dir = PathBuf::from(std::env::var_os("GSM_FRP_FIXTURE").unwrap()).canonicalize()?;
    let (_d, s) = fixture()?;
    let (release, bytes) = archive(&dir)?;
    let (ctx, _signal) = TaskContext::cancellation_signal_for_test();
    let prepare = || install::stage(&s.root, &bytes, release.clone());
    let (img, tmp) = prepare()?;
    receipt(s.publish(&ctx, Catalog::default(), img, tmp).await).context("首装")?;
    let control = port()?;
    let t = server(control);
    let settings = json!({"bindAddr":"127.0.0.1","proxyBindAddr":"127.0.0.1","bindPort":control,"auth":{"token":t.token.replace("{{","xx")}});
    let path = s.root.join("test-server.toml");
    fs::write(&path, toml::to_string(&settings)?)?;
    let server_exe = dir
        .join(format!("frp_0.72.1_{}_amd64", std::env::consts::OS))
        .join(format!("frps{}", std::env::consts::EXE_SUFFIX));
    let mut upstream = tokio::process::Command::new(server_exe)
        .arg("-c")
        .arg(path)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()?;
    tokio::time::timeout(Duration::from_secs(5), async {
        while tokio::net::TcpStream::connect((Ipv4Addr::LOCALHOST, control))
            .await
            .is_err()
        {
            sleep(Duration::from_millis(30)).await;
        }
    })
    .await?;
    let saved = s.with(|st| st.save("save", t.clone()))?;
    let bad = receipt(
        s.verify("target", saved["revision"].as_str().unwrap())
            .await,
    )?;
    assert_eq!(bad["state"], "error", "{bad}");
    let mut good = t;
    good.expected_revision = Some(saved["revision"].as_str().unwrap().into());
    good.token = settings["auth"]["token"].as_str().unwrap().into();
    let saved = s.with(|st| st.save("fix", good))?;
    let rev = saved["revision"].as_str().unwrap();
    let verified = receipt(s.verify("target", rev).await)?;
    assert_eq!(verified["state"], "online", "{verified}");
    let tcp = port()?;
    let udp = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))?
        .local_addr()?
        .port();
    let mut b = map(rev, "b", udp);
    b.protocol = Protocol::Udp;
    let (a, b) = tokio::join!(
        s.change("one", Change::Create(map(rev, "a", tcp))),
        s.change("two", Change::Create(b))
    );
    let a = receipt(a)?;
    let b = receipt(b)?;
    assert_eq!(a["state"], "online", "{a}");
    assert_eq!(b["state"], "online", "{b}");
    assert_eq!(a["generation"], b["generation"]);
    let duplicate = receipt(
        s.change("dup", Change::Create(map(rev, "duplicate", tcp)))
            .await,
    )?;
    assert_eq!(duplicate["state"], "error", "{duplicate}");
    let removed = receipt(
        s.change(
            "remove",
            Change::Delete(
                "duplicate".into(),
                duplicate["revision"].as_str().unwrap().into(),
            ),
        )
        .await,
    )?;
    assert_eq!(removed["localRevoked"], true);
    let off = receipt(
        s.change(
            "off",
            Change::Switch("a".into(), a["revision"].as_str().unwrap().into(), false),
        )
        .await,
    )?;
    assert_eq!(off["state"], "disabled");
    assert_eq!(
        s.with(|st| Ok(st.observations["b"].generation.clone()))?,
        b["generation"]
    );
    let args = json!({"expectedVersion":release.version})
        .as_object()
        .unwrap()
        .clone();
    assert!(
        s.maintenance("tunnel.client.uninstall", &args, &ctx)
            .await
            .is_err()
    );
    let slot = s.slot("target");
    slot.lock().await.as_mut().unwrap().stop().await?;
    for _ in 0..40 {
        s.maintain().await?;
        if s.with(|st| Ok(st.observations["b"].state == "online"))? {
            break;
        }
        sleep(Duration::from_millis(100)).await;
    }
    s.with(|st| {
        assert_eq!(st.observations["b"].state, "online");
        assert_ne!(st.observations["b"].generation, b["generation"]);
        assert_eq!(st.observations["a"].state, "disabled");
        Ok(())
    })?;
    let original = Catalog::load(&s.root)?.active.unwrap().instance;
    let (mut broken, tmp) = prepare()?;
    broken.release.version = "0.0.0".into();
    assert!(
        s.publish(&ctx, Catalog::load(&s.root)?, broken, tmp)
            .await
            .is_err()
    );
    assert_eq!(Catalog::load(&s.root)?.active.unwrap().instance, original);
    // 真正进入切换后使候选进程提前退出，不能仅验证预检失败未动旧版。
    let (candidate, tmp) = prepare()?;
    let before = s.with(|st| Ok(st.observations["b"].generation.clone()))?;
    let fail_candidate = async {
        loop {
            if s.with(|st| Ok(st.observations["b"].state == "pending"))? {
                let mut run = slot.lock().await;
                if let Some(client) = run.as_mut() {
                    client.stop().await?;
                    return Ok::<_, anyhow::Error>(());
                }
            }
            sleep(Duration::from_millis(5)).await;
        }
    };
    let (failed, interrupted) = tokio::join!(
        s.publish(&ctx, Catalog::load(&s.root)?, candidate, tmp),
        tokio::time::timeout(Duration::from_secs(5), fail_candidate)
    );
    interrupted??;
    assert!(matches!(
        failed,
        Err(CallError {
            code: CallCode::Unavailable,
            ..
        })
    ));
    assert_eq!(Catalog::load(&s.root)?.active.unwrap().instance, original);
    s.with(|st| {
        assert_eq!(st.observations["b"].state, "online");
        assert_ne!(st.observations["b"].generation, before);
        assert_eq!(st.observations["a"].state, "disabled");
        Ok(())
    })?;
    let (image, tmp) = prepare()?;
    receipt(s.publish(&ctx, Catalog::load(&s.root)?, image, tmp).await).context("原位切换")?;
    assert_ne!(Catalog::load(&s.root)?.active.unwrap().instance, original);
    receipt(
        s.change(
            "disable",
            Change::Switch("b".into(), b["revision"].as_str().unwrap().into(), false),
        )
        .await,
    )?;
    let v = receipt(s.maintenance("tunnel.client.uninstall", &args, &ctx).await)?;
    assert_eq!(v["installed"], false);
    let (image, tmp) = prepare()?;
    receipt(s.publish(&ctx, Catalog::load(&s.root)?, image, tmp).await).context("重装")?;
    s.maintain().await?;
    assert!(slot.lock().await.is_none());
    s.with(|st| {
        assert_eq!(st.group("target").len(), 2);
        assert_eq!(st.target("target")?.0, rev);
        Ok(())
    })?;
    upstream.kill().await?;
    s.stop().await?;
    Ok(())
}
