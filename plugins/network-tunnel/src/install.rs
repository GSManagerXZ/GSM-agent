use crate::{
    model,
    release::{Candidate, Release},
    store,
};
use anyhow::{Context, Result, ensure};
use gsm_network_sdk::{DownloadEvent, NetworkClient, Protocol, RequestOptions};
use gsm_plugin_sdk::TaskContext;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::{Cursor, Read, Write},
    path::{Path, PathBuf},
};

pub const LIMIT: usize = 64 * 1024 * 1024;
#[derive(Clone, Serialize, Deserialize)]
pub struct Image {
    pub release: Release,
    pub instance: String,
    pub sha256: String,
}
#[derive(Clone, Default, Serialize, Deserialize)]
pub struct Catalog {
    pub active: Option<Image>,
    pub last_check: Option<Candidate>,
    pub garbage: Vec<String>,
}
impl Catalog {
    pub fn load(root: &Path) -> Result<Self> {
        store::load(&root.join("client.json"))
    }
    pub fn save(&self, root: &Path) -> Result<()> {
        store::publish(&root.join("client.json"), &serde_json::to_vec(self)?)
    }
    pub fn version(&self) -> &str {
        self.active.as_ref().map_or("", |a| &a.release.version)
    }
    pub fn candidate(&self, release: Release) -> Result<Candidate> {
        Candidate::new(
            release,
            self.version(),
            self.active.as_ref().map_or("", |a| &a.instance),
        )
    }
    pub fn receipt(&self, ok: bool) -> Value {
        json!({"providerId":"frp","installed":self.active.is_some(),"available":ok,"version":self.version(),"sha256":self.active.as_ref().map_or("",|a|&a.sha256),"release":self.active.as_ref().map(|a|&a.release),"lastCheck":self.last_check,"cleanupPending":!self.garbage.is_empty()})
    }
    // 仅回收此前写入清单的随机文件，不扫描或删除用户自行安装的同名程序。
    pub fn clean(&mut self, root: &Path) -> Result<()> {
        if self.garbage.is_empty() {
            return Ok(());
        }
        for instance in &self.garbage {
            ensure!(
                self.active.as_ref().is_none_or(|a| a.instance != *instance),
                "客户端回收清单冲突，请核对备份"
            );
            let file = binary(root, instance)?;
            if let Err(e) = fs::remove_file(&file)
                && e.kind() != std::io::ErrorKind::NotFound
            {
                return Err(e).context("受管客户端文件清理失败");
            }
            ensure!(!file.try_exists()?, "受管客户端仍存在，请核对占用");
        }
        self.garbage.clear();
        self.save(root)
    }
}
fn binary(root: &Path, instance: &str) -> Result<PathBuf> {
    ensure!(
        instance.len() == 32 && instance.bytes().all(|b| b.is_ascii_hexdigit()),
        "受管程序标识损坏，已停止文件操作"
    );
    Ok(root.join(format!("frpc-{instance}{}", std::env::consts::EXE_SUFFIX)))
}
impl Image {
    pub fn path(&self, root: &Path) -> Result<PathBuf> {
        binary(root, &self.instance)
    }
    pub async fn available(&self, root: &Path) -> Result<bool> {
        let path = self.path(root)?;
        let digest = self.sha256.clone();
        tokio::task::spawn_blocking(move || {
            let meta = match fs::symlink_metadata(&path) {
                Ok(m) => m,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
                Err(e) => return Err(e.into()),
            };
            if !meta.is_file() || meta.len() > LIMIT as u64 {
                return Ok(false);
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                if meta.permissions().mode() & 0o100 == 0 {
                    return Ok(false);
                }
            }
            let mut hash = Sha256::new();
            std::io::copy(&mut fs::File::open(path)?, &mut hash)?;
            Ok(hex::encode(hash.finalize()) == digest)
        })
        .await?
    }
}
pub async fn available(root: &Path) -> Result<bool> {
    match Catalog::load(root)?.active {
        Some(a) => a.available(root).await,
        None => Ok(false),
    }
}

fn entry(name: &str, dir: bool, regular: bool, base: &str, exe: &str) -> Result<bool> {
    if dir && name.trim_end_matches('/') == base {
        return Ok(false);
    }
    let leaf = name
        .strip_prefix(base)
        .and_then(|s| s.strip_prefix('/'))
        .context("归档条目越出预期目录")?;
    ensure!(
        regular
            && !dir
            && !matches!(leaf, "" | "." | "..")
            && !leaf.contains(['/', '\\', ':', '\0']),
        "归档包含链接、越界路径或非普通文件"
    );
    Ok(leaf == exe)
}
fn extract(bytes: &[u8], windows: bool, version: &str) -> Result<Vec<u8>> {
    let base = format!(
        "frp_{version}_{}_amd64",
        if windows { "windows" } else { "linux" }
    );
    let exe = if windows { "frpc.exe" } else { "frpc" };
    let mut out = None;
    let mut copy = |file: &mut dyn Read| -> Result<()> {
        ensure!(out.is_none(), "发行包重复包含客户端");
        let mut buf = Vec::new();
        file.take(LIMIT as u64 + 1).read_to_end(&mut buf)?;
        ensure!(
            !buf.is_empty() && buf.len() <= LIMIT,
            "客户端为空或超过解包上限"
        );
        out = Some(buf);
        Ok(())
    };
    if windows {
        let mut archive = zip::ZipArchive::new(Cursor::new(bytes))?;
        for i in 0..archive.len() {
            let mut file = archive.by_index(i)?;
            let mode = file.unix_mode().unwrap_or(0) & 0o170000;
            ensure!(
                matches!(mode, 0 | 0o100000 | 0o040000) && !file.is_symlink(),
                "ZIP 条目不是普通文件或目录"
            );
            if entry(&file.name()?, file.is_dir(), file.is_file(), &base, exe)? {
                copy(&mut file)?;
            }
        }
    } else {
        let mut archive =
            tar::Archive::new(flate2::read::GzDecoder::new(bytes).take(3 * LIMIT as u64));
        for f in archive.entries()? {
            let mut file = f?;
            let kind = file.header().entry_type();
            if entry(
                std::str::from_utf8(&file.path_bytes())?,
                kind.is_dir(),
                kind.is_file(),
                &base,
                exe,
            )? {
                copy(&mut file)?;
            }
        }
    }
    out.context("发行包缺少所选平台客户端")
}

pub async fn download(ctx: &TaskContext, release: &Release) -> Result<Vec<u8>> {
    let mut request = RequestOptions::new(release.url(), "GSManager/network.tunnel");
    request.protocol = Protocol::PublicHttps;
    let mut stream = NetworkClient::new(ctx)
        .open_download(
            request,
            Some(
                hex::decode(&release.archive_sha256)?
                    .try_into()
                    .map_err(|_| anyhow::anyhow!("官方摘要无效"))?,
            ),
            None,
        )
        .await?;
    let mut bytes = Vec::new();
    while let Some(event) = stream.next().await? {
        match event {
            DownloadEvent::Data(chunk) => {
                ensure!(chunk.len() <= LIMIT - bytes.len(), "发行归档超过下载上限");
                bytes.extend(chunk);
            }
            DownloadEvent::Progress(progress) => {
                ctx.tasks
                    .report_progress(ctx.task_id.clone().unwrap(), progress)
                    .await?;
            }
        }
    }
    stream.finish()?;
    Ok(bytes)
}
pub fn stage(
    path: &Path,
    bytes: &[u8],
    release: Release,
) -> Result<(Image, tempfile::NamedTempFile)> {
    ensure!(
        bytes.len() as u64 == release.size
            && hex::encode(Sha256::digest(bytes)) == release.archive_sha256,
        "发行包长度或摘要不匹配，旧版未更改"
    );
    let exe = extract(bytes, cfg!(windows), &release.version)?;
    let image = Image {
        release,
        sha256: hex::encode(Sha256::digest(&exe)),
        instance: model::id(),
    };
    let mut file = tempfile::NamedTempFile::new_in(path)?;
    file.write_all(&exe)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.as_file()
            .set_permissions(fs::Permissions::from_mode(0o700))?;
    }
    file.as_file().sync_all()?;
    Ok((image, file))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn archives_reject_escape_and_links_but_accept_regular_files() -> Result<()> {
        for (leaf, link, ok) in [
            ("frpc", false, true),
            ("../frpc", false, false),
            ("frpc", true, false),
        ] {
            let mut zip = zip::ZipWriter::new(Cursor::new(vec![]));
            let options = zip::write::SimpleFileOptions::default();
            let name = format!("frp_1.2.3_windows_amd64/{leaf}.exe");
            if link {
                zip.add_symlink(name, "../other", options)?;
            } else {
                zip.start_file(name, options)?;
                zip.write_all(b"client")?;
            }
            assert_eq!(
                extract(&zip.finish()?.into_inner(), true, "1.2.3").is_ok(),
                ok
            );
            let mut tar = tar::Builder::new(flate2::write::GzEncoder::new(
                vec![],
                flate2::Compression::fast(),
            ));
            let mut h = tar::Header::new_gnu();
            h.set_size(6);
            h.set_mode(0o700);
            if link {
                h.set_entry_type(tar::EntryType::Symlink);
                h.set_link_name("../other")?;
            }
            let name = format!("frp_1.2.3_linux_amd64/{leaf}");
            h.as_mut_bytes()[..name.len()].copy_from_slice(name.as_bytes());
            h.set_cksum();
            tar.append(&h, &b"client"[..])?;
            assert_eq!(
                extract(&tar.into_inner()?.finish()?, false, "1.2.3").is_ok(),
                ok
            );
        }
        Ok(())
    }
}
