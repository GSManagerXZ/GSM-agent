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

fn container() -> bool {
    cfg!(target_os = "linux")
        && (env::var("GSM_CONTAINER_ACTIVATION").as_deref() == Ok("1")
            || (env::var_os("GSM_CONTAINER_BOOT").is_some()
                && env::var_os("GSM_GAME_UID").is_some()))
}

pub fn image_managed() -> bool {
    container() && env::var_os("GSM_CONTAINER_JDK_ROOT").is_some()
}

// 安装锁和暂存始终在 root(state)；容器只把已发布的 JDK 放在私有 state 旁边。
pub fn installations(state: &Path) -> Result<PathBuf> {
    if !container() {
        return Ok(root(state));
    }
    if !image_managed() {
        let volume = state
            .parent()
            .filter(|p| p.is_absolute())
            .context("容器节点卷路径无效，请核对启动入口后重试")?;
        return Ok(root(volume));
    }
    env::var_os("GSM_CONTAINER_JDK_ROOT")
        .map(PathBuf::from)
        .filter(|dir| dir.is_absolute())
        .context("镜像未配置内置 JDK 目录，请核对 GSM_CONTAINER_JDK_ROOT 后重建容器")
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
    let home = installations(state)?.join(id.to_string());
    read_home(&home, id, image_managed())
}

fn read_home(home: &Path, id: Uuid, image: bool) -> Result<Installation> {
    for dir in [home.to_owned(), home.join("bin")] {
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
            && fingerprint(home)? == item.fingerprint,
        "JDK 清单、版本文件或可执行文件不匹配，请重新选择环境"
    );
    if image {
        let release = fs::read_to_string(home.join("release"))?;
        check_image_version(&item, &release)?;
    }
    #[cfg(target_os = "linux")]
    if container() {
        use std::os::unix::fs::MetadataExt;
        let root = fs::symlink_metadata(home.parent().context("缺少 JDK 发布目录")?)?;
        ensure!(
            root.is_dir() && root.mode() & 0o022 == 0 && (!image || root.uid() == 0),
            "容器 JDK 发布目录不受保护，请核对卷权限后重试"
        );
        for file in [
            home.to_owned(),
            home.join("bin"),
            tool(home, "java"),
            tool(home, "javac"),
            home.join("release"),
            home.join(MANIFEST),
        ] {
            let meta = fs::symlink_metadata(file)?;
            ensure!(
                meta.uid() == root.uid() && meta.mode() & 0o022 == 0,
                "容器 JDK 启动文件或清单的属主或写权限异常，请核对镜像和节点卷后重试"
            );
        }
    }
    Ok(item)
}

fn check_image_version(item: &Installation, release: &str) -> Result<()> {
    let version = release
        .lines()
        .find_map(|line| line.strip_prefix("JAVA_VERSION="))
        .context("镜像 JDK 缺少 JAVA_VERSION，请核对镜像后重试")?
        .trim_matches('"');
    let major = version
        .strip_prefix("1.")
        .unwrap_or(version)
        .split(['.', '-', '_', '+'])
        .next()
        .and_then(|value| value.parse::<u16>().ok());
    ensure!(
        item.major > 0
            && major == Some(item.major)
            && matches!(item.provider.as_str(), "sponsor" | "adoptium" | "azul")
            && matches!(item.channel.as_str(), "ga" | "ea"),
        "镜像 JDK 主版本或来源与受管清单不符，请核对镜像后重试"
    );
    Ok(())
}

#[derive(Debug)]
pub struct Java {
    pub home: PathBuf,
    pub path: OsString,
}
impl Java {
    pub fn resolve(state: &Path, id: Uuid) -> Result<Self> {
        let home = installations(state)?.join(id.to_string());
        read_home(&home, id, image_managed())?;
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
            check_image_version(&meta, &format!("JAVA_VERSION=\"{major}.0.1\""))?;
            assert!(check_image_version(&meta, "JAVA_VERSION=\"1.8.0_422\"").is_err());
            assert!(check_image_version(&meta, "").is_err());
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
