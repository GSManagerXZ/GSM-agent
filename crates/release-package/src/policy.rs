use anyhow::{Context, Result, ensure};
use std::path::Path;

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct PluginPolicy {
    pub locked: bool,
    pub unsigned_generation: Option<String>,
}

impl PluginPolicy {
    pub fn read(agent_root: &Path) -> Result<Self> {
        #[cfg(target_os = "linux")]
        let (locked, generation) = (
            linux::read_flag(agent_root, linux::LOCK_FILE, b"locked-v1\n")?,
            linux::exception(agent_root)?,
        );
        #[cfg(windows)]
        let (locked, generation) = {
            let base = match agent_root.canonicalize() {
                Ok(base) => base,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    std::path::absolute(agent_root)?
                }
                Err(error) => return Err(error).context("无法核实节点签名策略安装位置"),
            };
            (
                windows::read_lock(windows::Target::Agent, &base)?,
                windows::read_exception(&base)?,
            )
        };
        #[cfg(not(any(target_os = "linux", windows)))]
        let (locked, generation) = {
            let _ = agent_root;
            (false, None)
        };
        Ok(Self {
            locked,
            unsigned_generation: if locked { None } else { generation },
        })
    }

    pub fn allow_unsigned(&self) -> bool {
        self.unsigned_generation.is_some()
    }

    pub fn for_state(state: &Path) -> Result<Self> {
        let state = std::path::absolute(state)?;
        Self::read(
            state
                .parent()
                .context("节点状态目录没有父目录，无法核实安装策略")?,
        )
    }

    pub fn require_generation(&self, expected: &str) -> Result<()> {
        ensure!(
            self.unsigned_generation.as_deref() == Some(expected),
            "本机未签名例外已关闭、锁定或重新开启；请按当前策略重新预览，未应用原归档"
        );
        Ok(())
    }
}

fn generation() -> Result<String> {
    use ring::rand::{SecureRandom, SystemRandom};
    let mut value = [0u8; 16];
    SystemRandom::new()
        .fill(&mut value)
        .map_err(|_| anyhow::anyhow!("无法生成未签名例外的本机授权代次"))?;
    Ok(value.iter().map(|b| format!("{b:02x}")).collect())
}

fn parse_generation(s: &str) -> Result<String> {
    ensure!(
        s.len() == 32
            && s.bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
        "本机未签名例外的授权代次损坏；未放行"
    );
    Ok(s.to_owned())
}

#[cfg(target_os = "linux")]
pub mod linux {
    use super::*;
    use std::{
        fs::{self, File},
        io::{self, Read, Write},
        os::unix::fs::{MetadataExt, PermissionsExt},
    };

    pub const LOCK_FILE: &str = "unsigned-plugins.lock";
    const EXCEPTION_FILE: &str = "unsigned-plugins.allowed";

    fn check_root(root: &Path) -> Result<()> {
        ensure!(root.is_absolute(), "签名策略需要绝对安装目录");
        for dir in root.ancestors() {
            let meta = fs::symlink_metadata(dir)?;
            ensure!(
                meta.is_dir() && meta.uid() == 0 && meta.mode() & 0o022 == 0,
                "签名策略父目录不是受 root 保护的常规目录"
            );
        }
        Ok(())
    }

    fn read(root: &Path, name: &str, limit: usize) -> Result<Option<Vec<u8>>> {
        let path = root.join(name);
        let meta = match fs::symlink_metadata(&path) {
            Ok(meta) => meta,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error).context("无法读取签名策略标记"),
        };
        check_root(root)?;
        ensure!(
            meta.is_file() && meta.uid() == 0 && meta.mode() & 0o022 == 0 && meta.nlink() == 1,
            "签名策略标记不是受 root 保护的常规文件"
        );
        let mut value = Vec::new();
        File::open(path)?
            .take(limit as u64 + 1)
            .read_to_end(&mut value)?;
        Ok(Some(value))
    }

    pub fn read_flag(root: &Path, name: &str, expected: &[u8]) -> Result<bool> {
        if let Some(value) = read(root, name, expected.len())? {
            ensure!(
                value == expected,
                "签名策略标记内容损坏；请从本机安装入口检查"
            );
            Ok(true)
        } else {
            Ok(false)
        }
    }

    pub(super) fn exception(root: &Path) -> Result<Option<String>> {
        read(root, EXCEPTION_FILE, 33)?
            .map(|value| {
                let text = std::str::from_utf8(&value)?
                    .strip_suffix('\n')
                    .context("本机未签名例外记录损坏")?;
                parse_generation(text)
            })
            .transpose()
    }

    fn publish(root: &Path, name: &str, value: &[u8]) -> Result<()> {
        let mut temp = tempfile::NamedTempFile::new_in(root)?;
        temp.write_all(value)?;
        temp.as_file()
            .set_permissions(fs::Permissions::from_mode(0o644))?;
        temp.as_file().sync_all()?;
        temp.persist_noclobber(root.join(name))
            .context("无法无覆盖地保存签名策略")?;
        File::open(root)?.sync_all()?;
        Ok(())
    }

    pub fn lock(root: &Path) -> Result<()> {
        check_root(root)?;
        if !read_flag(root, LOCK_FILE, b"locked-v1\n")? {
            publish(root, LOCK_FILE, b"locked-v1\n")?;
        }
        ensure!(
            read_flag(root, LOCK_FILE, b"locked-v1\n")?,
            "未能核实保存后的部署锁"
        );
        Ok(())
    }

    pub fn set_exception(root: &Path, enabled: bool) -> Result<()> {
        check_root(root)?;
        let current = PluginPolicy::read(root)?;
        if enabled {
            ensure!(!current.locked, "此部署已禁用未签名插件安装");
            if !current.allow_unsigned() {
                publish(
                    root,
                    EXCEPTION_FILE,
                    format!("{}\n", generation()?).as_bytes(),
                )?;
            }
        } else if exception(root)?.is_some() {
            fs::remove_file(root.join(EXCEPTION_FILE))?;
            File::open(root)?.sync_all()?;
        }
        Ok(())
    }
}

#[cfg(windows)]
pub mod windows;

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Barrier, Mutex};

    #[test]
    fn reopened_exception_does_not_revive_inflight_authorization() -> Result<()> {
        let state = Arc::new(Mutex::new(PluginPolicy {
            locked: false,
            unsigned_generation: Some("01".repeat(16)),
        }));
        let staged = Arc::new(Barrier::new(2));
        let changed = Arc::new(Barrier::new(2));
        std::thread::scope(|s| {
            let apply = s.spawn(|| -> Result<()> {
                let original = state.lock().unwrap().unsigned_generation.clone().unwrap();
                staged.wait();
                changed.wait();
                assert!(state.lock().unwrap().require_generation(&original).is_err());
                Ok(())
            });
            staged.wait();
            state.lock().unwrap().unsigned_generation = None;
            state.lock().unwrap().unsigned_generation = Some("02".repeat(16));
            changed.wait();
            apply.join().unwrap()
        })?;
        state.lock().unwrap().require_generation(&"02".repeat(16))?;
        assert!(parse_generation(&"0f".repeat(16)).is_ok());
        assert!(parse_generation(&"0F".repeat(16)).is_err());
        Ok(())
    }
}
