use anyhow::{Context, Result, ensure};
use std::{
    fs::File,
    path::{Path, PathBuf},
};

pub const STANDARD_DEPLOYMENT_PROTOCOL: u32 = 1;
pub const SETUP_MUTATION: &str = "setup-payload-transaction";
pub const SETUP_SNAPSHOT: &str = "standard-plugin-snapshot.json";
pub const SETUP_REMOVAL: &str = "whole-removal.json";
pub const STANDARD_PENDING: &str = "standard-deployment.pending";
const STANDARD_CONTENT: &[u8] = b"offline-only-v1\n";
pub const OFFLINE_UPDATE_REQUIRED: &str =
    "当前部署仅支持离线覆盖更新。请将新安装包与同批安装入口放在同一目录，通过安装入口更新。";

#[derive(Clone, Copy)]
pub enum Target {
    Agent,
    Panel,
}

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(tag = "operation", rename_all = "camelCase", deny_unknown_fields)]
pub enum SetupPayload {
    Apply { archive: PathBuf },
    Restore,
    Cleanup { id: String },
    Remove { id: String },
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OfflineSelection {
    pub archive_sha256: String,
    pub plugin_ids: Vec<String>,
}

pub fn installation_root(state: &Path) -> Result<PathBuf> {
    std::path::absolute(state)?
        .parent()
        .map(Path::to_owned)
        .context("节点状态目录没有父目录，无法核实安装策略")
}

pub fn offline_only(target: Target, root: &Path) -> Result<bool> {
    #[cfg(target_os = "linux")]
    let result = {
        let _ = target;
        linux::read_flag(root, linux::STANDARD_FILE, STANDARD_CONTENT)
    };
    #[cfg(windows)]
    let result = (|| {
        let root = match root.canonicalize() {
            Ok(root) => root,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                std::path::absolute(root)?
            }
            Err(error) => return Err(error.into()),
        };
        windows::read_standard(target, &root)
    })();
    #[cfg(not(any(target_os = "linux", windows)))]
    let result = {
        let _ = (target, root);
        Ok(false)
    };
    result.context("无法核实标准部署策略；请从本机安装入口检查")
}

pub fn pending_standard(root: &Path) -> Result<bool> {
    #[cfg(target_os = "linux")]
    return linux::read_flag(root, STANDARD_PENDING, STANDARD_CONTENT);
    #[cfg(windows)]
    {
        use std::{io::Read, os::windows::fs::MetadataExt};
        let path = root.join(STANDARD_PENDING);
        let meta = match std::fs::symlink_metadata(&path) {
            Ok(meta) => meta,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(error) => return Err(error.into()),
        };
        ensure!(
            meta.is_file() && meta.file_attributes() & 0x400 == 0,
            "标准部署待提交标记不是常规文件"
        );
        let mut contents = Vec::new();
        File::open(path)?
            .take(STANDARD_CONTENT.len() as u64 + 1)
            .read_to_end(&mut contents)?;
        ensure!(contents == STANDARD_CONTENT, "标准部署待提交标记内容不一致");
        Ok(true)
    }
    #[cfg(not(any(target_os = "linux", windows)))]
    {
        let _ = root;
        Ok(false)
    }
}

pub fn set_standard_pending(root: &Path) -> Result<()> {
    #[cfg(target_os = "linux")]
    return linux::publish_flag(root, STANDARD_PENDING, STANDARD_CONTENT);
    #[cfg(windows)]
    {
        use std::io::Write;
        if !pending_standard(root)? {
            let mut file = tempfile::NamedTempFile::new_in(root)?;
            file.write_all(STANDARD_CONTENT)?;
            file.as_file().sync_all()?;
            file.persist_noclobber(root.join(STANDARD_PENDING))?;
        }
        Ok(())
    }
    #[cfg(not(any(target_os = "linux", windows)))]
    {
        let _ = root;
        anyhow::bail!("本平台不支持设置标准部署")
    }
}

pub fn clear_standard_pending(root: &Path) -> Result<()> {
    if pending_standard(root)? {
        std::fs::remove_file(root.join(STANDARD_PENDING))?;
        #[cfg(unix)]
        File::open(root)?.sync_all()?;
    }
    Ok(())
}

pub fn agent_offline_only(state: &Path) -> Result<bool> {
    let root = installation_root(state)?;
    if offline_only(Target::Agent, &root)? {
        return Ok(true);
    }
    ensure!(
        !pending_standard(&root)?,
        "标准部署仍在安装事务中；请从本机安装入口恢复原事务"
    );
    Ok(false)
}

pub fn require_plugin_mode(state: &Path) -> Result<()> {
    ensure!(!agent_offline_only(state)?, "{OFFLINE_UPDATE_REQUIRED}");
    Ok(())
}

// 安装器发布保护标记、Agent 在线/离线修改、落盘交接均在同一状态目录上串行。
// 调用者不得在持有该锁时等待另一进程的 Agent 命令。
pub fn try_payload_lock(state: &Path) -> Result<File> {
    #[cfg(unix)]
    let file = File::open(state)?;
    #[cfg(not(unix))]
    let file = File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(state.join("plugin-payload.lock"))?;
    file.try_lock()
        .context("节点正在切换部署策略或插件载荷，未执行新写入；请先查询实际状态")?;
    Ok(file)
}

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
        Self::read(&installation_root(state)?)
    }

    pub fn require_generation(&self, expected: &str) -> Result<()> {
        ensure!(
            self.unsigned_generation.as_deref() == Some(expected),
            "本机未签名例外已关闭、锁定或重新开启；请按当前策略重新预览，未应用原归档"
        );
        Ok(())
    }
}

pub fn read_setup_file(root: &Path, name: &str, limit: usize) -> Result<Vec<u8>> {
    #[cfg(target_os = "linux")]
    let data = linux::read_setup_file(root, name, limit)?;
    #[cfg(windows)]
    let data = {
        use std::{io::Read, os::windows::fs::MetadataExt};
        let control = root.join(".gsm-setup");
        let path = control.join(name);
        for (path, directory) in [(root, true), (&control, true), (&path, false)] {
            let meta = std::fs::symlink_metadata(path)?;
            ensure!(
                meta.file_attributes() & 0x400 == 0
                    && if directory {
                        meta.is_dir()
                    } else {
                        meta.is_file()
                    },
                "受管安装事务不能经由重解析点或不匹配的文件类型读取"
            );
        }
        let mut data = Vec::new();
        File::open(path)?
            .take(limit as u64 + 1)
            .read_to_end(&mut data)?;
        data
    };
    #[cfg(not(any(target_os = "linux", windows)))]
    let data: Vec<u8> = anyhow::bail!("本平台不支持受管安装事务");
    ensure!(data.len() <= limit, "受管安装事务文件超出大小限制");
    Ok(data)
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
    pub const STANDARD_FILE: &str = "standard-deployment.lock";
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
        publish_flag(root, LOCK_FILE, b"locked-v1\n")
    }

    pub fn lock_standard(root: &Path) -> Result<()> {
        publish_flag(root, STANDARD_FILE, STANDARD_CONTENT)
    }

    pub(super) fn publish_flag(root: &Path, name: &str, value: &[u8]) -> Result<()> {
        check_root(root)?;
        if !read_flag(root, name, value)? {
            publish(root, name, value)?;
        }
        ensure!(read_flag(root, name, value)?, "未能核实保存后的部署锁");
        Ok(())
    }

    pub(super) fn read_setup_file(root: &Path, name: &str, limit: usize) -> Result<Vec<u8>> {
        read(&root.join(".gsm-setup"), name, limit)?.context("缺少受管安装事务文件")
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
    fn payload_lock_serializes_policy_activation_with_a_staged_request() -> Result<()> {
        let root = tempfile::tempdir()?;
        let state = root.path().join("state");
        std::fs::create_dir(&state)?;
        let arrived = Barrier::new(2);
        let activated = Barrier::new(2);
        std::thread::scope(|scope| -> Result<()> {
            let activation = try_payload_lock(&state)?;
            let staged = scope.spawn(|| -> Result<()> {
                let preview = require_plugin_mode(&state);
                let contested = try_payload_lock(&state).is_err();
                arrived.wait();
                activated.wait();
                preview?;
                assert!(contested);
                let _write = try_payload_lock(&state)?;
                assert!(
                    require_plugin_mode(&state).is_err(),
                    "旧预览不能代替争锁后的真实策略检查"
                );
                Ok(())
            });
            arrived.wait();
            // Windows 测试正常待提交，Linux 临时目录不归 root，因此也覆盖保护不可核实的拒绝分支。
            let written = std::fs::write(root.path().join(STANDARD_PENDING), STANDARD_CONTENT);
            drop(activation);
            activated.wait();
            written?;
            staged.join().unwrap()
        })
    }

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
