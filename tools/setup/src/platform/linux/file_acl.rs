use super::*;
use std::{
    collections::BTreeMap,
    ffi::CString,
    os::fd::{AsRawFd, FromRawFd},
    time::UNIX_EPOCH,
};

const ACCESS: &std::ffi::CStr = c"system.posix_acl_access";
const X: u16 = 1;
const RWX: u16 = 7;

#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
pub(super) struct Object {
    pub dev: u64,
    pub ino: u64,
    birth: Option<(u64, u32)>,
    uid: u32,
    gid: u32,
}

#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
pub(super) struct Acl {
    owner: u16,
    group: u16,
    other: u16,
    mask: Option<u16>,
    users: BTreeMap<u32, u16>,
    groups: BTreeMap<u32, u16>,
}

pub(super) struct Peer {
    pub uid: u32,
    pub gid: u32,
    pub supplementary: Vec<u32>,
}

impl Acl {
    fn from_mode(mode: u32) -> Self {
        Self {
            owner: ((mode >> 6) & 7) as u16,
            group: ((mode >> 3) & 7) as u16,
            other: (mode & 7) as u16,
            mask: None,
            users: BTreeMap::new(),
            groups: BTreeMap::new(),
        }
    }

    fn decode(bytes: &[u8], mode: u32) -> Result<Self> {
        // Linux UAPI：xattr 版本 2，随后是 little-endian tag / perm / id。
        ensure!(
            bytes.starts_with(&2u32.to_le_bytes())
                && bytes.len() >= 28
                && (bytes.len() - 4) % 8 == 0,
            "无法识别目录的 POSIX ACL 格式"
        );
        let mut acl = Self::from_mode(mode);
        for entry in bytes[4..].chunks_exact(8) {
            let tag = u16::from_le_bytes(entry[..2].try_into().unwrap());
            let perm = u16::from_le_bytes(entry[2..4].try_into().unwrap());
            let id = u32::from_le_bytes(entry[4..].try_into().unwrap());
            ensure!(perm <= 7, "POSIX ACL 权限无效");
            match tag {
                1 => acl.owner = perm,
                2 => {
                    acl.users.insert(id, perm);
                }
                4 => acl.group = perm,
                8 => {
                    acl.groups.insert(id, perm);
                }
                16 => acl.mask = Some(perm),
                32 => acl.other = perm,
                _ => bail!("POSIX ACL 含未知条目"),
            }
        }
        ensure!(acl.encode() == bytes, "POSIX ACL 条目不完整或顺序异常");
        Ok(acl)
    }

    fn encode(&self) -> Vec<u8> {
        let mut bytes = 2u32.to_le_bytes().to_vec();
        let mut entry = |tag: u16, perm: u16, id: u32| {
            bytes.extend(tag.to_le_bytes());
            bytes.extend(perm.to_le_bytes());
            bytes.extend(id.to_le_bytes());
        };
        entry(1, self.owner, u32::MAX);
        for (&uid, &perm) in &self.users {
            entry(2, perm, uid);
        }
        entry(4, self.group, u32::MAX);
        for (&gid, &perm) in &self.groups {
            entry(8, perm, gid);
        }
        if let Some(mask) = self.mask {
            entry(16, mask, u32::MAX);
        }
        entry(32, self.other, u32::MAX);
        bytes
    }

    pub(super) fn needs_grant(&self, object: &Object, peer: &Peer) -> Result<bool> {
        self.needs_permissions(object, peer, X)
    }

    pub(super) fn needs_root_grant(&self, object: &Object, peer: &Peer) -> Result<bool> {
        self.needs_permissions(object, peer, RWX)
    }

    fn needs_permissions(&self, object: &Object, peer: &Peer, required: u16) -> Result<bool> {
        let mask = self.mask.unwrap_or(7);
        let named = self.users.get(&peer.uid).copied();
        let perm = if peer.uid == object.uid {
            self.owner
        } else if let Some(named) = named {
            named & mask
        } else {
            let member = |gid| gid == peer.gid || peer.supplementary.contains(&gid);
            let mut matching = member(object.gid).then_some(self.group);
            for (&gid, &perm) in &self.groups {
                if member(gid) {
                    matching = Some(matching.unwrap_or(0) | perm);
                }
            }
            matching.map_or(self.other, |perm| perm & mask)
        };
        if perm & required == required {
            return Ok(false);
        }
        ensure!(
            peer.uid != object.uid && named.is_none(),
            "已有属主或管理员命名 ACL 权限不足；安装器不会覆盖，请由管理员核对"
        );
        ensure!(
            required == RWX || perm == 0,
            "仅添加遍历 ACL 会屏蔽该账号现有读写权限；安装器不会覆盖"
        );
        ensure!(
            object.birth.is_some(),
            "文件系统未报告目录创建身份，无法安全记录并撤销 ACL"
        );
        Ok(true)
    }

    pub(super) fn with_grants(&self, uids: impl Iterator<Item = u32>) -> Result<Self> {
        self.with_permissions(uids.map(|uid| (uid, X)))
    }

    pub(super) fn with_permissions(
        &self,
        grants: impl Iterator<Item = (u32, u16)>,
    ) -> Result<Self> {
        let mut next = self.clone();
        let mut needed = 0;
        for (uid, permissions) in grants {
            ensure!(
                uid != 0
                    && matches!(permissions, X | RWX)
                    && next.users.insert(uid, permissions).is_none(),
                "不能覆盖已有账号 ACL"
            );
            needed |= permissions;
        }
        if next.users.len() != self.users.len() {
            let mask = self.mask.unwrap_or(self.group);
            let added = needed & !mask;
            ensure!(
                added == 0
                    || (self.group & added == 0
                        && self
                            .users
                            .values()
                            .chain(self.groups.values())
                            .all(|p| p & added == 0)),
                "扩大 ACL 掩码会解锁其他主体原先受限的权限；请由管理员核对"
            );
            next.mask = Some(mask | needed);
        }
        Ok(next)
    }
}

#[repr(C)]
struct OpenHow {
    flags: u64,
    mode: u64,
    resolve: u64,
}

unsafe fn open_directory(parent: i32, path: &std::ffi::CStr, access: i32) -> i32 {
    let how = OpenHow {
        flags: (access | libc::O_DIRECTORY | libc::O_CLOEXEC) as u64,
        mode: 0,
        resolve: 0x02 | 0x04, // 与文件 Worker 一致：拒绝链接，允许跨挂载点。
    };
    unsafe {
        libc::syscall(
            libc::SYS_openat2,
            parent,
            path.as_ptr(),
            &how,
            size_of::<OpenHow>(),
        ) as i32
    }
}

pub(super) struct Directory {
    pub path: PathBuf,
    pub object: Object,
    file: fs::File,
}

impl Directory {
    pub(super) fn as_raw_fd(&self) -> i32 {
        self.file.as_raw_fd()
    }

    pub(super) fn open(path: &Path) -> Result<Self> {
        ensure!(path.is_absolute(), "目录不是宿主绝对路径");
        Self::open_at(libc::AT_FDCWD, path.as_os_str(), path)
    }

    pub(super) fn child(&self, name: &std::ffi::OsStr) -> Result<Self> {
        Self::open_at(self.as_raw_fd(), name, &self.path.join(name))
    }

    fn open_at(parent: i32, name: &std::ffi::OsStr, path: &Path) -> Result<Self> {
        let name = CString::new(name.as_bytes())?;
        let fd = unsafe { open_directory(parent, &name, libc::O_RDONLY) };
        if fd < 0 {
            return Err(io::Error::last_os_error())
                .with_context(|| format!("无法无链接打开目录 {}", path.display()));
        }
        let file = unsafe { fs::File::from_raw_fd(fd) };
        let object = Self::identity(&file.metadata()?);
        Ok(Self {
            path: path.to_owned(),
            object,
            file,
        })
    }

    fn identity(meta: &fs::Metadata) -> Object {
        Object {
            dev: meta.dev(),
            ino: meta.ino(),
            birth: meta
                .created()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|t| (t.as_secs(), t.subsec_nanos())),
            uid: meta.uid(),
            gid: meta.gid(),
        }
    }

    pub(super) fn snapshot(&self) -> Result<Acl> {
        let read = || -> Result<Acl> {
            let meta = self.file.metadata()?;
            ensure!(self.object == Self::identity(&meta), "目录属主或对象已变化");
            let fd = self.file.as_raw_fd();
            let len = unsafe { libc::fgetxattr(fd, ACCESS.as_ptr(), std::ptr::null_mut(), 0) };
            if len < 0 {
                let err = io::Error::last_os_error();
                return match err.raw_os_error() {
                    Some(libc::ENODATA | libc::EOPNOTSUPP) => Ok(Acl::from_mode(meta.mode())),
                    _ => Err(err.into()),
                };
            }
            ensure!((1..=65536).contains(&len), "POSIX ACL 大小异常");
            let mut bytes = vec![0u8; len as usize];
            let n = unsafe {
                libc::fgetxattr(fd, ACCESS.as_ptr(), bytes.as_mut_ptr().cast(), bytes.len())
            };
            if n < 0 {
                return Err(io::Error::last_os_error().into());
            }
            ensure!(n == len, "读取时 POSIX ACL 已变化");
            Acl::decode(&bytes, meta.mode())
        };
        read().with_context(|| format!("无法核对目录 {} 的访问 ACL", self.path.display()))
    }

    pub(super) fn switch(&self, from: &Acl, to: &Acl) -> Result<()> {
        let current = self.snapshot()?;
        if &current == to {
            return Ok(());
        }
        ensure!(
            &current == from,
            "目录 {} 的 ACL 已被外部修改，未覆盖；请核对后重试",
            self.path.display()
        );
        // 写回仅含基本条目的 ACL 时，内核会恢复原模式位并移除扩展访问 ACL。
        let bytes = to.encode();
        let result = unsafe {
            libc::fsetxattr(
                self.file.as_raw_fd(),
                ACCESS.as_ptr(),
                bytes.as_ptr().cast(),
                bytes.len(),
                0,
            )
        };
        if result != 0 {
            return Err(io::Error::last_os_error()).with_context(|| {
                format!(
                    "无法更新目录 {} 的 POSIX 遍历 ACL；请检查文件系统的 ACL 支持后重试",
                    self.path.display()
                )
            });
        }
        self.file
            .sync_all()
            .with_context(|| format!("无法持久化目录 {} 的 ACL", self.path.display()))?;
        ensure!(
            &self.snapshot()? == to,
            "目录 {} 的遍历 ACL 写入后核验不一致",
            self.path.display()
        );
        Ok(())
    }
}

pub(super) fn verify(root: &Path, identity: (u64, u64), peer: &Peer) -> Result<()> {
    let path = CString::new(root.as_os_str().as_bytes())?;
    let pid = unsafe { libc::fork() };
    if pid < 0 {
        return Err(io::Error::last_os_error()).context("无法创建服务身份探针");
    }
    if pid == 0 {
        unsafe {
            if libc::setgroups(peer.supplementary.len(), peer.supplementary.as_ptr()) != 0
                || libc::setgid(peer.gid) != 0
                || libc::setuid(peer.uid) != 0
            {
                libc::_exit(250);
            }
            let fd = open_directory(libc::AT_FDCWD, &path, libc::O_PATH);
            let mut stat: libc::stat = std::mem::zeroed();
            if fd < 0 || libc::fstat(fd, &mut stat) != 0 {
                libc::_exit(io::Error::last_os_error().raw_os_error().unwrap_or(252));
            }
            if (stat.st_dev as u64, stat.st_ino as u64) != identity {
                libc::_exit(251);
            }
            if libc::syscall(
                libc::SYS_faccessat2,
                fd,
                c"".as_ptr(),
                libc::R_OK | libc::W_OK | libc::X_OK,
                libc::AT_EMPTY_PATH | libc::AT_EACCESS,
            ) != 0
            {
                libc::_exit(io::Error::last_os_error().raw_os_error().unwrap_or(252));
            }
            libc::_exit(0);
        }
    }
    let mut status = 0;
    while unsafe { libc::waitpid(pid, &mut status, 0) } != pid {
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error.into());
        }
    }
    let code = if libc::WIFEXITED(status) {
        libc::WEXITSTATUS(status)
    } else {
        252
    };
    match code {
        0 => Ok(()),
        250 => bail!("无法切换到 Agent 服务 UID/GID 和附加组"),
        251 => bail!("探针看到的宿主授权根 {} 身份已变化", root.display()),
        252 => bail!("宿主授权根 {} 的服务身份探针未完成", root.display()),
        n => Err(io::Error::from_raw_os_error(n)).with_context(|| {
            format!(
                "Agent 服务 UID {} 无法读写或遍历宿主授权根 {}；请检查权限、只读挂载及安全策略",
                peer.uid,
                root.display()
            )
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grant_never_enlarges_existing_effective_entries() -> Result<()> {
        let mut acl = Acl::from_mode(0o740);
        acl.mask = Some(4);
        acl.users.insert(200, 6);
        acl.groups.insert(100, 4);
        let mut next = acl.with_grants([900].into_iter())?;
        assert_eq!(next.mask, Some(5));
        assert_eq!(next.users.remove(&900), Some(X));
        next.mask = acl.mask;
        assert_eq!(next, acl);
        assert_eq!(Acl::decode(&acl.encode(), 0o740)?, acl);
        acl.users.insert(200, 7);
        assert!(acl.with_grants([900].into_iter()).is_err());
        acl.mask = Some(5);
        assert!(acl.with_grants([900].into_iter()).is_ok());
        assert!(acl.with_grants([200].into_iter()).is_err());
        Ok(())
    }

    #[test]
    fn respects_admin_entries_and_effective_supplementary_groups() -> Result<()> {
        let object = Object {
            dev: 1,
            ino: 2,
            uid: 0,
            gid: 987,
            birth: Some((1, 0)),
        };
        let peer = Peer {
            uid: 999,
            gid: 999,
            supplementary: vec![987],
        };
        assert!(Acl::from_mode(0o700).needs_grant(&object, &peer)?);
        assert!(!Acl::from_mode(0o710).needs_grant(&object, &peer)?);
        assert!(Acl::from_mode(0o740).needs_grant(&object, &peer).is_err());
        let mut acl = Acl::from_mode(0o711);
        acl.users.insert(peer.uid, 0);
        acl.mask = Some(1);
        assert!(acl.needs_grant(&object, &peer).is_err());
        Ok(())
    }

    #[test]
    fn root_permissions_never_unlock_other_acl_entries_or_replace_admin_users() -> Result<()> {
        let object = Object {
            dev: 1,
            ino: 2,
            uid: 0,
            gid: 987,
            birth: Some((1, 0)),
        };
        let peer = Peer {
            uid: 999,
            gid: 999,
            supplementary: vec![],
        };
        let original = Acl::from_mode(0o700);
        assert!(original.needs_root_grant(&object, &peer)?);
        let updated = original.with_permissions([(peer.uid, RWX)].into_iter())?;
        assert!(!updated.needs_root_grant(&object, &peer)?);
        assert_eq!(updated.users.get(&peer.uid), Some(&RWX));
        let mut existing = original.clone();
        existing.users.insert(peer.uid, X);
        existing.mask = Some(X);
        assert!(existing.needs_root_grant(&object, &peer).is_err());
        let mut masked = original.clone();
        masked.users.insert(100, RWX);
        masked.mask = Some(X);
        assert!(
            masked
                .with_permissions([(peer.uid, RWX)].into_iter())
                .is_err()
        );
        masked.mask = Some(RWX);
        assert!(
            masked
                .with_permissions([(peer.uid, RWX)].into_iter())
                .is_ok()
        );
        Ok(())
    }
}
