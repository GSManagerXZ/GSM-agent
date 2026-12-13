//! 安装器写、Runner 只读。只解释 v1 清单，不从请求或清单接受宿主路径。
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    env,
    ffi::OsString,
    fs, io,
    path::{Path, PathBuf},
};
use uuid::Uuid;

pub const MANIFEST: &str = "gsm-jdk.json";
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Installation {
    pub schema: u32,
    pub environment_id: Uuid,
    pub version: String,
    pub provider: String,
    pub channel: String,
    pub major: u16,
    pub os: String,
    pub arch: String,
    pub archive_sha256: String,
    pub fingerprint: String,
}

pub fn root(state: &Path) -> PathBuf {
    state.join("java-v1")
}
pub fn tool(home: &Path, name: &str) -> PathBuf {
    home.join("bin")
        .join(format!("{name}{}", env::consts::EXE_SUFFIX))
}

pub fn fingerprint(home: &Path) -> Result<String> {
    let mut hash = Sha256::new();
    for file in [
        tool(home, "java"),
        tool(home, "javac"),
        home.join("release"),
    ] {
        let meta = fs::symlink_metadata(&file)
            .with_context(|| format!("找不到 JDK 文件 {}，请重新选择环境", file.display()))?;
        ensure!(
            meta.is_file() && meta.len() <= 32 * 1024 * 1024,
            "JDK 启动文件类型或大小异常，请检查安装"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            ensure!(
                file.ends_with("release") || meta.permissions().mode() & 0o111 != 0,
                "JDK 工具不可执行，请检查权限"
            );
        }
        hash.update(meta.len().to_le_bytes());
        io::copy(&mut fs::File::open(file)?, &mut hash)?;
    }
    Ok(format!("{:x}", hash.finalize()))
}

pub fn read(state: &Path, id: Uuid) -> Result<Installation> {
    let home = root(state).join(id.to_string());
    for dir in [home.clone(), home.join("bin")] {
        ensure!(
            fs::symlink_metadata(dir)
                .context("找不到已绑定的 JDK，请检查节点或重新选择环境")?
                .is_dir(),
            "JDK 目录已替换，请检查安装"
        );
    }
    let path = home.join(MANIFEST);
    let meta = fs::symlink_metadata(&path)?;
    ensure!(
        meta.is_file() && meta.len() < 16384,
        "JDK 清单异常，请检查安装"
    );
    let item: Installation = serde_json::from_slice(&fs::read(path)?)?;
    ensure!(
        item.schema == 1
            && item.environment_id == id
            && item.os == env::consts::OS
            && item.arch == env::consts::ARCH
            && fingerprint(&home)? == item.fingerprint,
        "JDK 清单、版本文件或可执行文件不匹配，请重新选择环境"
    );
    Ok(item)
}

#[derive(Debug)]
pub struct Java {
    pub home: PathBuf,
    pub path: OsString,
}
impl Java {
    pub fn resolve(state: &Path, id: Uuid) -> Result<Self> {
        read(state, id)?;
        let home = root(state).join(id.to_string());
        #[cfg(windows)]
        let home = match home.to_str().and_then(|s| s.strip_prefix(r"\\?\")) {
            Some(s) if s.as_bytes().get(1) == Some(&b':') && s.encode_utf16().count() < 260 => {
                PathBuf::from(s)
            }
            _ => home,
        };
        let old = env::var_os("PATH");
        let path = env::join_paths(
            std::iter::once(home.join("bin")).chain(old.iter().flat_map(env::split_paths)),
        )
        .context("JDK 路径无法加入进程 PATH")?;
        Ok(Self { home, path })
    }
    pub fn overrides(&self) -> [(&'static str, &std::ffi::OsStr); 2] {
        [
            ("JAVA_HOME", self.home.as_os_str()),
            ("PATH", self.path.as_os_str()),
        ]
    }
    pub fn program(&self, program: &str) -> PathBuf {
        if program == "java"
            || cfg!(windows)
                && (program.eq_ignore_ascii_case("java.exe")
                    || program.eq_ignore_ascii_case("java"))
        {
            tool(&self.home, "java")
        } else {
            program.into()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn distinct_versions_spaces_script_and_replaced_release() -> Result<()> {
        let state = tempfile::Builder::new()
            .prefix("node with spaces ")
            .tempdir()?;
        let mut ids = Vec::new();
        for major in [17, 21] {
            let id = Uuid::new_v4();
            ids.push(id);
            let dir = root(state.path()).join(id.to_string());
            fs::create_dir_all(dir.join("bin"))?;
            for name in ["java", "javac"] {
                let p = tool(&dir, name);
                fs::write(&p, name)?;
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    fs::set_permissions(p, fs::Permissions::from_mode(0o755))?;
                }
            }
            fs::write(dir.join("release"), major.to_string())?;
            let meta = Installation {
                schema: 1,
                environment_id: id,
                major,
                version: major.to_string(),
                provider: "azul".into(),
                channel: "ga".into(),
                arch: env::consts::ARCH.into(),
                os: env::consts::OS.into(),
                archive_sha256: String::new(),
                fingerprint: fingerprint(&dir)?,
            };
            fs::write(dir.join(MANIFEST), serde_json::to_vec(&meta)?)?;
        }
        let java = Java::resolve(state.path(), ids[0])?;
        assert_eq!(java.program("java"), tool(&java.home, "java"));
        assert_eq!(java.program("bash"), Path::new("bash"));
        assert_eq!(java.program("/opt/java"), Path::new("/opt/java"));
        assert_eq!(
            env::split_paths(&java.path).next().unwrap(),
            java.home.join("bin")
        );
        fs::write(java.home.join("release"), "21")?;
        assert!(Java::resolve(state.path(), ids[0]).is_err());
        assert!(Java::resolve(state.path(), Uuid::new_v4()).is_err());
        assert_eq!(read(state.path(), ids[1])?.major, 21);
        Ok(())
    }
}
