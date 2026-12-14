use super::*;
use flate2::{Compression, write::GzEncoder};
use serde_json::{Value, json};

const WORKER: &[u8] = b"sample worker";
const AGENT: &[u8] = b"sample agent";
const README: &[u8] = b"release notes";

fn sha(data: &[u8]) -> String {
    format!("{:x}", Sha256::digest(data))
}

struct Fixture {
    manifest: Value,
    payload: Vec<(String, Vec<u8>)>,
    plugin_entry: String,
    agent_entry: String,
}

fn fixture(format: Format) -> Fixture {
    let os = format.os();
    let suffix = if os == "windows" { ".exe" } else { "" };
    let name = format!("demo-worker{suffix}");
    let plugin_entry = format!("plugins/demo.sample/{name}");
    let agent_entry = format!("bin/gsm-agent{suffix}");
    let plugin_manifest = format!(
        r#"{{ "entry": "{name}", "ipcMajor": 1, "pluginId": "demo.sample", "os": "{os}", "arch": "{ARCH}", "version": "0.2.0" }}"#,
    );
    // 独立按宿主字段顺序拼写紧凑 JSON，确认实际文件的字段顺序、空格不影响包标识。
    let compact = format!(
        r#"{{"pluginId":"demo.sample","version":"0.2.0","os":"{os}","arch":"{ARCH}","entry":"{name}","ipcMajor":1}}"#,
    );
    let package_digest = sha(format!("{compact}{}", sha(WORKER)).as_bytes());
    let manifest = json!({
        "formatVersion": 1, "os": os, "arch": ARCH,
        "files": [{"path": "README.md", "sha256": sha(README)}],
        "components": [
            {"id": "gsm-agent", "kind": "agent", "version":"0.1.0", "path": agent_entry,
             "dependencies":[], "files":[{"path":agent_entry, "sha256":sha(AGENT)}]},
            {"id": "demo.sample", "kind": "plugin", "version":"0.2.0", "path": "plugins/demo.sample",
             "packageDigest":package_digest, "dependencies":[{"id":"gsm-agent", "ipcMajor":1}],
             "files":[{"path":plugin_entry, "sha256":sha(WORKER)},
                      {"path":"plugins/demo.sample/plugin.json", "sha256":sha(plugin_manifest.as_bytes())}]}
        ]
    });
    let payload = vec![
        ("README.md".into(), README.to_vec()),
        (agent_entry.clone(), AGENT.to_vec()),
        (
            "plugins/demo.sample/plugin.json".into(),
            plugin_manifest.into_bytes(),
        ),
        (plugin_entry.clone(), WORKER.to_vec()),
    ];
    Fixture {
        manifest,
        payload,
        plugin_entry,
        agent_entry,
    }
}

fn bundle(path: &Path, format: Format, fixture: &Fixture) -> Result<()> {
    bundle_with_manifest(
        path,
        format,
        fixture,
        serde_json::to_vec_pretty(&fixture.manifest)?,
    )
}

fn bundle_with_manifest(
    path: &Path,
    format: Format,
    fixture: &Fixture,
    manifest: Vec<u8>,
) -> Result<()> {
    let file = File::create(path)?;
    let mut entries = fixture.payload.clone();
    entries.push((MANIFEST.into(), manifest));
    match format {
        Format::Zip => {
            let mut zip = zip::ZipWriter::new(file);
            let options = zip::write::SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Deflated);
            for (name, data) in entries {
                zip.start_file(name, options)?;
                zip.write_all(&data)?;
            }
            zip.finish()?;
        }
        Format::TarGz => {
            let mut tar = tar::Builder::new(GzEncoder::new(file, Compression::fast()));
            for (name, data) in entries {
                let mut header = tar::Header::new_gnu();
                header.set_size(data.len() as u64);
                header.set_mode(0o644);
                tar.append_data(&mut header, name, data.as_slice())?;
            }
            tar.into_inner()?.finish()?;
        }
    }
    Ok(())
}

fn test_signing_key(other: bool) -> Result<(Vec<u8>, ReleasePublicKey)> {
    // RFC 8032 的公开向量，仅供隔离夹具使用。
    let seed = if other {
        "4ccd089b28ff96da9db6c346ec114e0f5b8a319f35aba624da8cf6ed4fb8a6fb"
    } else {
        "9d61b19deffd5a60ba844af492ec2cc44449c5697b326919703bac031cae7f60"
    };
    let mut doc = vec![
        0x30, 0x2e, 0x02, 0x01, 0x00, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x04, 0x22, 0x04,
        0x20,
    ];
    for pair in seed.as_bytes().chunks_exact(2) {
        doc.push(u8::from_str_radix(std::str::from_utf8(pair)?, 16)?);
    }
    let public = release_public_key_from_pkcs8(&doc)?;
    Ok((doc, public))
}

#[test]
fn panel_v3_can_be_staged_without_agent_and_rejects_legacy_type() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("release");
    for format in [Format::Zip, Format::TarGz] {
        let mut data = fixture(format);
        let panel_entry = if format == Format::Zip {
            "bin/gsm-panel.exe"
        } else {
            "bin/gsm-panel"
        };
        let panel = json!({"id":"gsm-panel", "kind":"panel", "version":"0.1.0", "path":panel_entry, "panelSchema":1,
            "dependencies":[], "files":[{"path":panel_entry, "sha256":sha(b"panel")}]});
        data.payload.push((panel_entry.into(), b"panel".to_vec()));
        data.manifest["components"]
            .as_array_mut()
            .unwrap()
            .push(panel.clone());
        bundle(&path, format, &data)?;
        assert!(Package::open(&path).is_err(), "v1 不允许 Panel");
        data.manifest["formatVersion"] = json!(3);
        data.manifest["components"][1]["defaultSelected"] = json!(false);
        bundle(&path, format, &data)?;
        let package = Package::open(&path)?;
        let staged = package.stage(&["gsm-panel"])?;
        assert_eq!(fs::read(staged.path().join(panel_entry))?, b"panel");
        assert!(!staged.path().join(&data.agent_entry).exists());
        assert!(!staged.path().join(&data.plugin_entry).exists());
        data.payload
            .retain(|(name, _)| name == panel_entry || name == "README.md");
        data.manifest["components"] = json!([panel]);
        bundle(&path, format, &data)?;
        let package = Package::open(&path)?;
        assert!(package.stage(&["gsm-agent"]).is_err());
        assert_eq!(package.manifest().components[0].panel_schema, Some(1));
        data.manifest["components"][0]["panelSchema"] = json!(0);
        bundle(&path, format, &data)?;
        assert!(
            Package::open(&path).is_err(),
            "必须明确声明有效的数据库版本"
        );
    }
    Ok(())
}

#[test]
fn unsigned_snapshot_validates_every_payload_without_reopening_the_source() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("unsigned.bundle");
    for format in [Format::Zip, Format::TarGz] {
        let mut data = fixture(format);
        bundle(&path, format, &data)?;
        let valid = Package::open_pinned_for(&path, format.os(), ARCH)?;
        data.payload[3].1 = b"invalid worker bytes".to_vec();
        bundle(&path, format, &data)?;
        let broken = Package::open_pinned_for(&path, format.os(), ARCH)?;
        valid.verify_payloads()?;
        assert!(broken.verify_payloads().is_err());
        assert_eq!(
            fs::read(valid.stage(&["gsm-agent"])?.path().join(&data.agent_entry))?,
            AGENT
        );
    }
    Ok(())
}

#[test]
fn verified_package_stages_from_the_same_private_snapshot() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let (key, public) = test_signing_key(false)?;
    let (_, other) = test_signing_key(true)?;
    let path = temp.path().join("signed.bundle");
    for (format, version) in [(Format::Zip, 1), (Format::TarGz, 2)] {
        let mut data = fixture(format);
        data.manifest["formatVersion"] = json!(version);
        bundle(&path, format, &data)?;
        assert!(Package::open(&path).is_ok());
        assert!(
            Package::open_verified(&path, &[public])
                .unwrap_err()
                .to_string()
                .contains("缺少")
        );
        let manifest = serde_json::to_vec_pretty(&data.manifest)?;
        let envelope = sign_release_manifest(&manifest, key.as_ref())?;
        data.payload.push((RELEASE_SIGNATURE_PATH.into(), envelope));
        bundle_with_manifest(&path, format, &data, manifest)?;
        Package::open_for(&path, format.os(), ARCH)?.stage(&["gsm-agent"])?;
        assert!(Package::open_verified_for(&path, format.os(), "wrong-arch", &[public]).is_err());
        let verified = Package::open_verified_for(&path, format.os(), ARCH, &[other, public])?;
        assert!(
            Package::open_verified_file_for(File::open(&path)?, format.os(), ARCH, &[other])
                .is_err()
        );
        let from_handle =
            Package::open_verified_file_for(File::open(&path)?, format.os(), ARCH, &[public])?;
        assert_eq!(verified.key_id(), release_key_id(&public));
        assert_eq!(verified.fingerprint(), sha(&fs::read(&path)?));
        assert_eq!(from_handle.fingerprint(), verified.fingerprint());
        assert_eq!(verified.manifest().format_version, version);

        // 删除来源，替换为可读但内容不同的未签名文件；认证对象不能再读该路径。
        fs::remove_file(&path)?;
        let replacement = fixture(format);
        bundle(&path, format, &replacement)?;
        assert!(Package::open_verified(&path, &[public]).is_err());
        assert_eq!(
            verified.plugin_manifest("demo.sample")?.plugin_id,
            "demo.sample"
        );
        let staged = verified.stage_plugin_for("demo.sample", format.os(), ARCH)?;
        assert_eq!(fs::read(staged.path().join(&data.plugin_entry))?, WORKER);
        let staged = from_handle.stage(&["gsm-agent"])?;
        assert_eq!(fs::read(staged.path().join(&data.agent_entry))?, AGENT);
        assert!(!staged.path().join(&data.plugin_entry).exists());
        assert!(!staged.path().join(RELEASE_SIGNATURE_PATH).exists());
        assert_eq!(
            fs::read(
                verified
                    .stage(&["gsm-agent"])?
                    .path()
                    .join(&data.agent_entry)
            )?,
            AGENT
        );
    }
    Ok(())
}

#[test]
fn signature_rejects_wrong_keys_forgery_and_manifest_changes() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("bundle");
    let format = Format::Zip;
    let (key, public) = test_signing_key(false)?;
    let (wrong_key, wrong_public) = test_signing_key(true)?;
    let mut data = fixture(format);
    let manifest = serde_json::to_vec_pretty(&data.manifest)?;
    let envelope = sign_release_manifest(&manifest, key.as_ref())?;
    assert!(sign_release_manifest(&manifest, b"not a private key").is_err());
    data.payload
        .push((RELEASE_SIGNATURE_PATH.into(), envelope.clone()));
    bundle(&path, format, &data)?;
    assert!(Package::open_verified(&path, &[]).is_err());
    assert!(
        Package::open_verified(&path, &[wrong_public])
            .unwrap_err()
            .to_string()
            .contains("受信")
    );

    // 不重序列化验证：JSON 语义相同，原字节不同也必须拒绝。
    let mut changed = manifest.clone();
    changed.push(b'\n');
    bundle_with_manifest(&path, format, &data, changed)?;
    assert!(
        Package::open_verified(&path, &[public])
            .unwrap_err()
            .to_string()
            .contains("验证失败")
    );

    let mut forgery: Value =
        serde_json::from_slice(&sign_release_manifest(&manifest, wrong_key.as_ref())?)?;
    forgery["keyId"] = json!(release_key_id(&public));
    data.payload.last_mut().unwrap().1 = serde_json::to_vec(&forgery)?;
    bundle(&path, format, &data)?;
    assert!(
        Package::open_verified(&path, &[public])
            .unwrap_err()
            .to_string()
            .contains("验证失败")
    );
    let mut injected: Value = serde_json::from_slice(&envelope)?;
    injected["publicKey"] = json!(vec![0u8; 32]);
    data.payload.last_mut().unwrap().1 = serde_json::to_vec(&injected)?;
    bundle(&path, format, &data)?;
    assert!(
        Package::open_verified(&path, &[public])
            .unwrap_err()
            .to_string()
            .contains("JSON")
    );
    Ok(())
}

#[test]
fn only_completely_absent_signature_can_use_unsigned_exception() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("candidate.archive");
    let (owner, public) = test_signing_key(false)?;
    let (_, wrong) = test_signing_key(true)?;
    for format in [Format::Zip, Format::TarGz] {
        let mut fixture = fixture(format);
        let open = |key| Package::open_classified_for(&path, format.os(), ARCH, key);
        bundle(&path, format, &fixture)?;
        let (_, status) = open(&public)?;
        assert_eq!(status, SignatureStatus::Absent);
        status.require(true, true)?;
        assert!(status.require(false, true).is_err());
        assert!(status.require(true, false).is_err());
        fixture.payload.push((
            RELEASE_SIGNATURE_PATH.into(),
            sign_release_manifest(&serde_json::to_vec_pretty(&fixture.manifest)?, &owner)?,
        ));
        bundle(&path, format, &fixture)?;
        let (verified, status) = open(&public)?;
        assert_eq!(status, SignatureStatus::Verified(release_key_id(&public)));
        status.require(false, false)?;
        verified.verify_payloads()?;
        assert!(open(&wrong).is_err());
        fixture.payload.last_mut().unwrap().1 = b"{}".to_vec();
        bundle(&path, format, &fixture)?;
        assert!(open(&public).is_err());
    }
    assert!(parse_public_key(&"00".repeat(32)).is_err());
    assert!(parse_public_key(&"ff".repeat(32)).is_err());
    assert_eq!(
        parse_public_key("d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a")?,
        public
    );
    Ok(())
}

#[test]
fn signed_manifest_does_not_bypass_payload_hashes_or_reserved_entry_rules() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("bundle");
    let (key, public) = test_signing_key(false)?;
    for format in [Format::Zip, Format::TarGz] {
        let mut data = fixture(format);
        let manifest = serde_json::to_vec_pretty(&data.manifest)?;
        let envelope = sign_release_manifest(&manifest, key.as_ref())?;
        data.payload
            .push((RELEASE_SIGNATURE_PATH.into(), envelope.clone()));
        let worker = data
            .payload
            .iter_mut()
            .find(|(name, _)| name == &data.plugin_entry)
            .unwrap();
        worker.1[0] ^= 1;
        bundle(&path, format, &data)?;
        let verified = Package::open_verified(&path, &[public])?;
        let Err(error) = verified.stage(&["demo.sample"]) else {
            panic!("已验签的清单不应放行被篡改的 Worker")
        };
        assert!(format!("{error:#}").contains("SHA-256"));

        data.payload.last_mut().unwrap().1 = vec![b' '; signature::MAX_SIGNATURE_JSON as usize + 1];
        bundle(&path, format, &data)?;
        assert!(
            Package::open_verified(&path, &[public])
                .unwrap_err()
                .to_string()
                .contains("大小")
        );
        for name in [
            "Release-signature.json",
            "release-signature.json/other",
            "meta/release-signature.json",
        ] {
            *data.payload.last_mut().unwrap() = (name.into(), envelope.clone());
            bundle(&path, format, &data)?;
            assert!(Package::open_verified(&path, &[public]).is_err());
        }
        *data.payload.last_mut().unwrap() = (RELEASE_SIGNATURE_PATH.into(), envelope.clone());
        data.manifest["files"]
            .as_array_mut()
            .unwrap()
            .push(json!({"path": RELEASE_SIGNATURE_PATH, "sha256": sha(&envelope)}));
        data.payload.last_mut().unwrap().1 =
            sign_release_manifest(&serde_json::to_vec_pretty(&data.manifest)?, key.as_ref())?;
        bundle(&path, format, &data)?;
        assert!(
            Package::open_verified(&path, &[public])
                .unwrap_err()
                .to_string()
                .contains("重复声明")
        );
        if format == Format::TarGz {
            data.payload.push((RELEASE_SIGNATURE_PATH.into(), envelope));
            bundle(&path, format, &data)?;
            assert!(
                Package::open_verified(&path, &[public])
                    .unwrap_err()
                    .to_string()
                    .contains("重复条目")
            );
        }
    }
    let mut catalog = Catalog::default();
    assert!(catalog.add(RELEASE_SIGNATURE_PATH, true, 0).is_err());
    catalog.add(RELEASE_SIGNATURE_PATH, false, 100)?;
    assert!(catalog.add(RELEASE_SIGNATURE_PATH, false, 100).is_err());
    Ok(())
}

#[test]
fn file_executor_is_a_linux_v2_system_payload() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("file-executor.bundle");
    let entry = "bin/gsm-file-executor";
    for format in [Format::Zip, Format::TarGz] {
        let mut fixture = fixture(format);
        fixture.manifest["arch"] = json!("x86_64");
        fixture.manifest["formatVersion"] = json!(2);
        fixture.manifest["components"].as_array_mut().unwrap().push(json!({
            "id": "gsm-file-executor", "kind": "fileExecutor", "version": "0.1.0", "path": entry,
            "dependencies": [], "files": [{"path": entry, "sha256": sha(AGENT)}]
        }));
        fixture.payload.push((entry.into(), AGENT.to_vec()));
        bundle(&path, format, &fixture)?;
        if matches!(format, Format::TarGz) {
            let package = Package::open_for(&path, "linux", "x86_64")?;
            let stage = package.stage(&["gsm-file-executor"])?;
            assert_eq!(fs::read(stage.path().join(entry))?, AGENT);
            assert!(!stage.path().join(&fixture.agent_entry).exists());
            fixture.manifest["formatVersion"] = json!(1);
            bundle(&path, format, &fixture)?;
        }
        assert!(Package::open_for(&path, format.os(), "x86_64").is_err());
    }
    Ok(())
}

#[test]
fn stages_only_selected_components_in_both_formats() -> Result<()> {
    let temp = tempfile::tempdir()?;
    for format in [Format::Zip, Format::TarGz] {
        let path = temp.path().join("renamed.backup");
        let fixture = fixture(format);
        bundle(&path, format, &fixture)?;
        let package = Package::open_for(&path, format.os(), ARCH)?;
        assert_eq!(package.path(), path);
        assert_eq!(package.fingerprint(), sha(&fs::read(&path)?));
        assert_eq!(package.manifest().components[1].id, "demo.sample");
        assert_eq!(
            package.manifest().components[1].dependencies[0].ipc_major,
            Some(1)
        );
        assert!(Package::open_for(&path, format.os(), "other-arch").is_err());
        assert!(package.stage(&["missing"]).is_err());
        assert!(package.stage(&["demo.sample", "demo.sample"]).is_err());
        let stage = package.stage(&["demo.sample"])?;
        let staged_dir = stage.path().to_owned();
        let worker = staged_dir.join(fixture.plugin_entry);
        assert_eq!(fs::read(&worker)?, WORKER);
        assert!(!staged_dir.join(&fixture.agent_entry).exists());
        assert!(!staged_dir.join("README.md").exists());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(fs::metadata(worker)?.permissions().mode() & 0o777, 0o700);
        }
        drop(stage);
        assert!(!staged_dir.exists());
        let stage = package.stage(&["gsm-agent"])?;
        assert_eq!(fs::read(stage.path().join(fixture.agent_entry))?, AGENT);
        assert!(!stage.path().join("plugins").exists());
    }
    Ok(())
}

#[test]
fn opt_in_defaults_require_v2_and_do_not_change_staging() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("bundle");
    for format in [Format::Zip, Format::TarGz] {
        let mut data = fixture(format);
        bundle(&path, format, &data)?;
        assert!(Package::open(&path)?.manifest().components[1].default_selected());
        for invalid in [json!(false), json!(true), Value::Null] {
            data.manifest["components"][1]["defaultSelected"] = invalid;
            bundle(&path, format, &data)?;
            assert!(Package::open(&path).is_err());
        }
        data.manifest["formatVersion"] = json!(2);
        bundle(&path, format, &data)?;
        assert!(Package::open(&path).is_err());
        data.manifest["components"][1]["defaultSelected"] = json!(false);
        bundle(&path, format, &data)?;
        let package = Package::open(&path)?;
        assert!(package.manifest().components[0].default_selected());
        assert!(!package.manifest().components[1].default_selected());
        assert_eq!(
            fs::read(
                package
                    .stage(&["demo.sample"])?
                    .path()
                    .join(&data.plugin_entry)
            )?,
            WORKER
        );
        data.manifest["components"][0]["defaultSelected"] = json!(false);
        bundle(&path, format, &data)?;
        assert!(Package::open(&path).is_err());
    }
    Ok(())
}

#[test]
fn discovers_by_contents_and_reports_invalid_candidates() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let native = if OS == "windows" {
        Format::Zip
    } else {
        Format::TarGz
    };
    let path = temp.path().join("release.with-no-format-suffix");
    bundle(&path, native, &fixture(native))?;
    let opposite = if native == Format::Zip {
        Format::TarGz
    } else {
        Format::Zip
    };
    bundle(&temp.path().join("foreign"), opposite, &fixture(opposite))?;
    fs::write(temp.path().join("notes.zip"), b"not an archive")?;
    let result = discover(temp.path())?;
    assert_eq!(result.packages.len(), 1);
    assert_eq!(result.packages[0].path(), path);
    assert_eq!(result.rejected.len(), 1);
    assert!(result.rejected[0].0.ends_with("foreign"));
    let all = discover_all(temp.path())?;
    assert_eq!(all.packages.len(), 2);
    assert!(all.rejected.is_empty());
    let foreign = all
        .packages
        .iter()
        .find(|p| p.path().ends_with("foreign"))
        .unwrap();
    assert_eq!(foreign.plugin_manifest("demo.sample")?.os, opposite.os());
    assert!(foreign.stage_plugin_for("demo.sample", OS, ARCH).is_err());
    assert!(
        foreign
            .stage_plugin_for("demo.sample", opposite.os(), ARCH)
            .is_ok()
    );
    Ok(())
}

#[test]
fn rejects_replaced_archive_even_with_same_manifest() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("bundle");
    let mut fixture = fixture(Format::Zip);
    bundle(&path, Format::Zip, &fixture)?;
    let original = Package::open_for(&path, "windows", ARCH)?;
    fixture.payload.reverse();
    bundle(&path, Format::Zip, &fixture)?;
    let replacement = Package::open_for(&path, "windows", ARCH)?;
    assert_ne!(replacement.fingerprint(), original.fingerprint());
    assert!(original.stage(&["gsm-agent"]).is_err());
    assert!(replacement.stage(&["gsm-agent"]).is_ok());
    Ok(())
}

#[test]
fn verifies_selected_sha_and_plugin_package_digest() -> Result<()> {
    let temp = tempfile::tempdir()?;
    for format in [Format::Zip, Format::TarGz] {
        let path = temp.path().join("bundle");
        let mut data = fixture(format);
        data.manifest["components"][1]["files"][0]["sha256"] = json!(sha(b"other build"));
        bundle(&path, format, &data)?;
        let package = Package::open_for(&path, format.os(), ARCH)?;
        assert!(package.stage(&["gsm-agent"]).is_ok());
        assert!(
            format!("{:#}", package.stage(&["demo.sample"]).err().unwrap()).contains("SHA-256")
        );
        let mut data = fixture(format);
        data.manifest["components"][1]["packageDigest"] = json!(sha(b"other build"));
        bundle(&path, format, &data)?;
        let package = Package::open_for(&path, format.os(), ARCH)?;
        assert!(
            format!("{:#}", package.stage(&["demo.sample"]).err().unwrap())
                .contains("packageDigest")
        );
    }
    Ok(())
}

#[test]
fn metadata_requires_a_valid_inner_digest_and_matching_optional_mirror() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("bundle");
    for format in [Format::Zip, Format::TarGz] {
        let mut data = fixture(format);
        let mut manifest: Manifest = serde_json::from_slice(&data.payload[2].1)?;
        manifest.description = Some("sample description".into());
        manifest.default_enabled = Some(false);
        data.payload[2].1 = serde_json::to_vec_pretty(&manifest)?;
        let component = &mut data.manifest["components"][1];
        component["pluginManifest"] = serde_json::to_value(&manifest)?;
        component["files"][1]["sha256"] = json!(sha(&data.payload[2].1));
        component["packageDigest"] = json!(plugin_digest(&manifest, &sha(WORKER))?);
        bundle(&path, format, &data)?;
        let package = Package::open(&path)?;
        let metadata = package.plugin_manifest("demo.sample")?;
        assert_eq!(metadata.description.as_deref(), Some("sample description"));
        assert_eq!(metadata.default_enabled, Some(false));
        assert!(package.plugin_manifest("gsm-agent").is_err());
        assert!(
            package
                .stage_plugin_for("demo.sample", format.os(), ARCH)
                .is_ok()
        );
        data.manifest["components"][1]["pluginManifest"]["description"] = json!("tampered");
        bundle(&path, format, &data)?;
        assert!(package.plugin_manifest("demo.sample").is_err());
        let replacement = Package::open(&path)?;
        assert!(
            format!(
                "{:#}",
                replacement.plugin_manifest("demo.sample").unwrap_err()
            )
            .contains("镜像")
        );
        assert!(replacement.stage(&["demo.sample"]).is_err());
        data.manifest["components"][1]["files"][1]["sha256"] = json!(sha(b"wrong inner"));
        bundle(&path, format, &data)?;
        let error = Package::open(&path)?
            .plugin_manifest("demo.sample")
            .unwrap_err();
        assert!(format!("{error:#}").contains("SHA-256"));
    }
    Ok(())
}

#[test]
fn validates_inventory_and_component_roles_before_any_staging() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("bundle");
    let mut data = fixture(Format::Zip);
    data.payload.pop();
    bundle(&path, Format::Zip, &data)?;
    assert!(Package::open_for(&path, "windows", ARCH).is_err());
    let mut data = fixture(Format::Zip);
    data.payload.push(("notes.txt".into(), Vec::new()));
    bundle(&path, Format::Zip, &data)?;
    assert!(Package::open_for(&path, "windows", ARCH).is_err());
    let mut data = fixture(Format::Zip);
    data.manifest["components"][0]["path"] = json!("README.md");
    bundle(&path, Format::Zip, &data)?;
    assert!(Package::open_for(&path, "windows", ARCH).is_err());
    let mut data = fixture(Format::Zip);
    data.manifest["components"][1]["dependencies"][0]["ipcMajor"] = json!(2);
    bundle(&path, Format::Zip, &data)?;
    let package = Package::open_for(&path, "windows", ARCH)?;
    assert!(package.plugin_manifest("demo.sample").is_err());
    assert!(package.stage(&["demo.sample"]).is_err());
    data.manifest["components"][1]["dependencies"][0]["ipcMajor"] = json!(0);
    bundle(&path, Format::Zip, &data)?;
    assert!(Package::open_for(&path, "windows", ARCH).is_err());
    Ok(())
}

#[test]
fn path_validation_preserves_portable_paths_and_rejects_aliases() -> Result<()> {
    for path in [
        "bin/gsm-agent.exe",
        "plugins/demo.future/worker_1",
        "docs/info.md",
    ] {
        safe_path(path)?;
    }
    for path in [
        "a/../b",
        "/file",
        "C:/file",
        "a\\b",
        "a//b",
        "a/./b",
        "bin/a.",
        "bin/a ",
        "bin/a:b",
        "bin/CON.txt",
        "bin/FILE~1.TXT",
        "a/naïve",
        "a\0b",
    ] {
        assert!(safe_path(path).is_err(), "{path:?}");
    }
    let mut catalog = Catalog::default();
    catalog.add("bin", true, 0)?;
    catalog.add("bin/file", false, 0)?;
    assert!(catalog.add("bin/file", false, 0).is_err());
    assert!(catalog.add("bin/File", false, 0).is_err());
    assert!(catalog.add("BIN/other", false, 0).is_err());
    assert!(catalog.add("bin/file/other", false, 0).is_err());
    Ok(())
}

#[test]
fn enforces_actual_stream_lengths_before_writing_more() -> Result<()> {
    let mut target = tempfile::tempfile()?;
    assert!(copy_verified(&mut &b"extra"[..], &mut target, 4, 10, &sha(b"extr")).is_err());
    assert_eq!(target.metadata()?.len(), 0);
    assert!(copy_verified(&mut &b"short"[..], &mut target, 6, 10, &sha(b"short")).is_err());
    let mut tar = TarBudget {
        inner: &b"sample"[..],
        used: 0,
        max: 4,
    };
    assert!(tar.read(&mut [0; 8]).is_err());
    Ok(())
}

#[test]
fn tar_accepts_r1_gnu_long_paths() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("bundle");
    let mut data = fixture(Format::TarGz);
    let long = format!("docs/{}.md", "long-path-".repeat(12));
    data.manifest["files"]
        .as_array_mut()
        .unwrap()
        .push(json!({"path":long, "sha256":sha(README)}));
    data.payload.push((long, README.to_vec()));
    bundle(&path, Format::TarGz, &data)?;
    Package::open_for(&path, "linux", ARCH)?;
    Ok(())
}

#[test]
fn tar_allows_regular_entries_but_rejects_link_types() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("bundle");
    for kind in [
        tar::EntryType::Regular,
        tar::EntryType::Link,
        tar::EntryType::Symlink,
    ] {
        let gz = GzEncoder::new(File::create(&path)?, Compression::fast());
        let mut tar = tar::Builder::new(gz);
        let mut header = tar::Header::new_gnu();
        header.set_size(0);
        header.set_entry_type(kind);
        tar.append_data(&mut header, "entry", io::empty())?;
        tar.into_inner()?.finish()?;
        assert_eq!(
            walk(&mut File::open(&path)?, Format::TarGz, |_, _, _| Ok(())).is_ok(),
            kind.is_file()
        );
    }
    Ok(())
}

#[test]
fn open_existing_r1_archives_when_available() -> Result<()> {
    let dist = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../dist/r1");
    for format in [Format::Zip, Format::TarGz] {
        let os = format.os();
        let ext = if format == Format::Zip {
            "zip"
        } else {
            "tar.gz"
        };
        for stem in ["gsm-agent", "demo-echo-0.2.0"] {
            let path = dist.join(format!("{stem}-{os}-x86_64.{ext}"));
            if path.is_file() {
                let package = Package::open_for(&path, os, "x86_64")?;
                let selected: Vec<_> = package
                    .manifest()
                    .components
                    .iter()
                    .map(|c| c.id.as_str())
                    .collect();
                let staged = package.stage(&selected)?;
                assert!(
                    staged
                        .path()
                        .join("plugins/demo.echo/plugin.json")
                        .is_file()
                );
            }
        }
    }
    Ok(())
}
