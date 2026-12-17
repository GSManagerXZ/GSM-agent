use anyhow::{Context, Result};
use base64::{engine::general_purpose::STANDARD, write::EncoderWriter};
use flate2::{Compression, write::GzEncoder};
use std::{
    fs::{self, File},
    io::{self, Write},
    path::{Path, PathBuf},
};

pub fn publish(binary: &Path, dir: &Path) -> Result<PathBuf> {
    if cfg!(windows) {
        let path = dir.join("gsm-setup.exe");
        fs::copy(binary, &path).context("无法复制 Windows 离线安装入口")?;
        return Ok(path);
    }
    write_linux(binary, dir)
}

pub(crate) fn write_linux(binary: &Path, dir: &Path) -> Result<PathBuf> {
    let path = dir.join("gsm-setup.sh");
    let mut out = File::create_new(&path)?;
    let header = include_str!("linux-setup.stub").replace("\r\n", "\n");
    let header = header.replace("@SHA256@", &crate::release::digest(binary)?);
    let first_line = header.lines().count() + 1;
    writeln!(
        out,
        "{}",
        header
            .trim_end()
            .replace("@PAYLOAD_LINE@", &first_line.to_string())
    )?;
    // 脚本自带可信管理程序；识别、校验包以前不解出或执行包内程序。
    {
        let mut encoder = EncoderWriter::new(&mut out, &STANDARD);
        let mut gzip = GzEncoder::new(&mut encoder, Compression::default());
        io::copy(&mut File::open(binary)?, &mut gzip)?;
        gzip.finish()?;
        encoder.finish()?;
    }
    writeln!(out)?;
    out.sync_all()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755))?;
    }
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::Engine as _;
    use std::io::Read as _;

    #[test]
    fn linux_entry_embeds_the_exact_manager_at_the_declared_line() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let manager = dir.path().join("manager");
        fs::write(&manager, b"GSM\0\n\xff")?;
        let script = fs::read_to_string(write_linux(&manager, dir.path())?)?;
        let line: usize = script
            .split_once("tail -n +")
            .unwrap()
            .1
            .split_whitespace()
            .next()
            .unwrap()
            .parse()?;
        let encoded = script.lines().nth(line - 1).unwrap();
        let compressed = STANDARD.decode(encoded)?;
        let mut result = Vec::new();
        flate2::read::GzDecoder::new(compressed.as_slice()).read_to_end(&mut result)?;
        assert_eq!(result, fs::read(&manager)?);
        assert!(script.contains(&crate::release::digest(&manager)?));
        Ok(())
    }
}
