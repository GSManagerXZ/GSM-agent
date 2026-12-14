use super::*;
use flate2::{Compression, write::GzEncoder};

/// 所有者本机离线签名，不就地替换、不改签。目标只会在完整独立复核后发布。
pub fn sign_archive(
    input: &Path,
    output: &Path,
    expected_sha: &str,
    pkcs8: &[u8],
) -> Result<String> {
    ensure!(
        valid_digest(expected_sha),
        "须提供已核实原包的完整小写 SHA-256"
    );
    let output = std::path::absolute(output)?;
    ensure!(!output.try_exists()?, "签名目标已存在，不覆盖");
    let (source, _) = Package::open_pinned(input, None, None)?;
    ensure!(
        source.fingerprint() == expected_sha,
        "待签包与已核实原包摘要不符"
    );
    let manifest = source.with_snapshot(|file| {
        let mut manifest = Vec::new();
        walk(file, source.package.format, |name, _, data| {
            ensure!(name != RELEASE_SIGNATURE_PATH, "原包已有签名封套，拒绝换签");
            if name == MANIFEST {
                data.read_to_end(&mut manifest)?;
            }
            Ok(())
        })?;
        Ok(manifest)
    })?;
    source.verify_payloads()?;
    for component in &source.manifest().components {
        if component.kind == "plugin" {
            source.plugin_manifest(&component.id)?;
        }
    }
    let signature = sign_release_manifest(&manifest, pkcs8)?;
    let public = release_public_key_from_pkcs8(pkcs8)?;
    let mut output_file =
        tempfile::NamedTempFile::new_in(output.parent().context("签名目标缺少父目录")?)?;
    source.with_snapshot(|file| {
        match source.package.format {
            Format::Zip => {
                let mut archive = zip::ZipWriter::new(output_file.as_file_mut());
                let options = zip::write::SimpleFileOptions::default()
                    .compression_method(zip::CompressionMethod::Deflated);
                walk(file, Format::Zip, |name, _, data| {
                    archive.start_file(name, options)?;
                    io::copy(data, &mut archive)?;
                    Ok(())
                })?;
                archive.start_file(RELEASE_SIGNATURE_PATH, options)?;
                archive.write_all(&signature)?;
                archive.finish()?;
            }
            Format::TarGz => {
                let mut archive = tar::Builder::new(GzEncoder::new(
                    output_file.as_file_mut(),
                    Compression::fast(),
                ));
                fn append(
                    archive: &mut tar::Builder<impl Write>,
                    name: &str,
                    size: u64,
                    data: impl Read,
                ) -> Result<()> {
                    let mut header = tar::Header::new_gnu();
                    header.set_size(size);
                    header.set_mode(
                        if name.starts_with("bin/")
                            || (name.starts_with("plugins/") && !name.ends_with("/plugin.json"))
                        {
                            0o755
                        } else {
                            0o644
                        },
                    );
                    archive.append_data(&mut header, name, data)?;
                    Ok(())
                }
                walk(file, Format::TarGz, |name, size, data| {
                    append(&mut archive, name, size, data)
                })?;
                append(
                    &mut archive,
                    RELEASE_SIGNATURE_PATH,
                    signature.len() as u64,
                    signature.as_slice(),
                )?;
                archive.into_inner()?.finish()?;
            }
        }
        Ok(())
    })?;
    output_file.as_file().sync_all()?;
    let verified = Package::open_verified(output_file.path(), &[public])?;
    verified.verify_payloads()?;
    let fingerprint = verified.fingerprint().to_owned();
    output_file
        .persist_noclobber(&output)
        .context("无法发布签名包；目标可能已存在")?;
    Ok(fingerprint)
}
