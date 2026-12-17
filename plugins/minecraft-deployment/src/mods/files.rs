//! 目录句柄只由当前任务持有。Linux 经已打开的目录定位，Windows 禁止已核对的路径段被改名。
use super::{MAX_SIZE, Release, Target};
use crate::{
    paths,
    state::{self, Store},
};
use anyhow::{Context, Result, bail, ensure};
use gsm_steam_maintenance::{Scope, object_id};
use serde::{Deserialize, Serialize};
use sha1::Sha1;
use sha2::{Digest, Sha256, Sha512};
use std::{
    fs::{self, File, OpenOptions},
    io::{ErrorKind, Read, Seek},
    path::{Path, PathBuf},
};
use uuid::Uuid;

pub(super) struct Directory {
    original: PathBuf,
    pub path: PathBuf,
    pub scope: Scope,
    _pins: Vec<File>,
}

impl Directory {
    pub fn open(path: &Path) -> Result<Self> {
        paths::reject_redirected(path).map_err(super::failure)?;
        let scope = Scope::capture(path)?;
        // 记录写法可能带尾斜杠；逐级固定与打开目录都用去尾斜杠的实际路径，避免系统解析末级链接。
        let physical = paths::unsuffixed(path);
        let mut pins = vec![];
        #[cfg(windows)]
        let anchored = {
            use std::os::windows::fs::OpenOptionsExt;
            use windows_sys::Win32::Storage::FileSystem::*;
            for part in physical.ancestors().collect::<Vec<_>>().into_iter().rev() {
                let handle = OpenOptions::new()
                    .access_mode(FILE_TRAVERSE)
                    .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
                    .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
                    .open(part)?;
                let meta = handle.metadata()?;
                ensure!(
                    meta.is_dir() && !paths::redirected(&meta),
                    "目录经过重解析点，未写入"
                );
                pins.push(handle);
            }
            path.to_owned()
        };
        #[cfg(unix)]
        let anchored = {
            use std::os::unix::{fs::OpenOptionsExt, io::AsRawFd};
            let dir = OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
                .open(physical)?;
            let anchored = PathBuf::from(format!("/proc/self/fd/{}", dir.as_raw_fd()));
            pins.push(dir);
            anchored
        };
        ensure!(
            Scope::capture(&anchored)? == scope,
            "打开时目录身份改变，请刷新后重试"
        );
        let dir = Self {
            original: path.into(),
            path: anchored,
            scope,
            _pins: pins,
        };
        dir.verify()?;
        Ok(dir)
    }
    pub fn verify(&self) -> Result<()> {
        paths::reject_redirected(&self.original).map_err(super::failure)?;
        ensure!(
            Scope::capture(&self.original)? == self.scope,
            "目标目录已替换，请核对原任务"
        );
        Ok(())
    }
    pub fn child(&self, name: &str, create: bool) -> Result<Option<Self>> {
        self.verify()?;
        let child = self.path.join(name);
        if create {
            match fs::create_dir(&child) {
                Ok(()) => state::sync_directory(&self.path)?,
                Err(e) if e.kind() == ErrorKind::AlreadyExists => (),
                Err(e) => return Err(e).context("创建模组目录失败"),
            }
        }
        let Some(meta) = metadata(&child)? else {
            return Ok(None);
        };
        ensure!(
            meta.is_dir() && !paths::redirected(&meta),
            "模组目标不是普通目录，不能经链接写入"
        );
        let dir = Self::open(&self.original.join(name))?;
        self.verify()?;
        ensure!(Scope::capture(&child)? == dir.scope, "模组目录身份已改变");
        Ok(Some(dir))
    }
}

pub fn metadata(path: &Path) -> Result<Option<fs::Metadata>> {
    match fs::symlink_metadata(path) {
        Ok(m) => Ok(Some(m)),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

pub fn open_file(path: &Path, create: bool) -> Result<File> {
    let mut options = OpenOptions::new();
    options.read(true).write(create).create_new(create);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::*;
        options
            .share_mode(FILE_SHARE_READ)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .mode(0o644);
    }
    let file = options.open(path)?;
    let meta = file.metadata()?;
    ensure!(
        meta.is_file() && !paths::redirected(&meta),
        "目标文件不是普通文件"
    );
    Ok(file)
}

pub fn opened_id(file: &File, path: &Path) -> Result<String> {
    let id = object_id(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::io::AsRawFd;
        ensure!(
            id == object_id(Path::new(&format!("/proc/self/fd/{}", file.as_raw_fd())))?,
            "文件名与已打开文件身份不一致"
        );
    }
    #[cfg(windows)]
    let _ = file; // 打开时已禁止改名和删除。
    Ok(id)
}

pub fn publish(file: &File, path: &Path, destination: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::{
            ffi::CString,
            os::unix::{ffi::OsStrExt, io::AsRawFd},
        };
        let src = CString::new(format!("/proc/self/fd/{}", file.as_raw_fd()))?;
        let dst = CString::new(destination.as_os_str().as_bytes())?;
        // 从已经校验的打开文件创建硬链接；目标已存在时系统原子拒绝，绝不先删除。
        if unsafe {
            libc::linkat(
                libc::AT_FDCWD,
                src.as_ptr(),
                libc::AT_FDCWD,
                dst.as_ptr(),
                libc::AT_SYMLINK_FOLLOW,
            )
        } != 0
        {
            return Err(std::io::Error::last_os_error().into());
        }
        let _ = path;
    }
    #[cfg(windows)]
    {
        let _ = file;
        fs::hard_link(path, destination)?;
    }
    state::sync_directory(destination.parent().unwrap())?;
    Ok(())
}

pub fn digest(file: &mut File, release: Option<&Release>) -> Result<String> {
    file.rewind()?;
    let mut sha = Sha256::new();
    let mut one = Sha1::new();
    let mut strong = Sha512::new();
    let mut buf = [0; 65536];
    let mut size = 0;
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        size += n as u64;
        ensure!(size <= MAX_SIZE, "JAR 超过校验大小上限");
        sha.update(&buf[..n]);
        match release.map(|r| r.algorithm.as_str()) {
            Some("sha512") => strong.update(&buf[..n]),
            Some("sha1") => one.update(&buf[..n]),
            _ => (),
        }
    }
    let local = hex::encode(sha.finalize());
    if let Some(r) = release {
        ensure!(size == r.size, "上游文件长度不符，未安装");
        let upstream = match r.algorithm.as_str() {
            "sha1" => hex::encode(one.finalize()),
            "sha512" => hex::encode(strong.finalize()),
            "sha256" => local.clone(),
            _ => bail!("摘要算法不支持"),
        };
        ensure!(
            r.digest.eq_ignore_ascii_case(&upstream),
            "上游文件摘要不匹配，未安装"
        );
    }
    Ok(local)
}

pub fn jar(file: &mut File, target: &Target) -> Result<()> {
    file.rewind()?;
    let mut zip = zip::ZipArchive::new(file).context("文件不是有效的 JAR")?;
    ensure!(!zip.is_empty() && zip.len() <= 65536, "JAR 条目数量异常");
    let mut found = false;
    let mut total = 0u64;
    for i in 0..zip.len() {
        let entry = zip.by_index(i).context("JAR 条目不可读取")?;
        let name = entry.name()?;
        ensure!(
            entry.enclosed_name().is_some() && !entry.is_symlink() && !name.contains('\\'),
            "JAR 包含越界路径或链接"
        );
        total = total.saturating_add(entry.size());
        ensure!(total <= 1024 * 1024 * 1024, "JAR 解压总量超过校验上限");
        // 每种加载器只认自己的描述文件；插件类共用 plugin.yml，NeoForge 不接受 Forge 的 mods.toml。
        let descriptor = match target.core {
            crate::model::ModLoader::Paper
            | crate::model::ModLoader::Spigot
            | crate::model::ModLoader::Bukkit
            | crate::model::ModLoader::Purpur
            | crate::model::ModLoader::Folia
            | crate::model::ModLoader::Leaves
            | crate::model::ModLoader::Pufferfish => {
                matches!(name.as_ref(), "plugin.yml" | "paper-plugin.yml")
            }
            crate::model::ModLoader::Fabric => name == "fabric.mod.json",
            crate::model::ModLoader::Forge => {
                matches!(name.as_ref(), "META-INF/mods.toml" | "mcmod.info")
            }
            crate::model::ModLoader::Neoforge => name == "META-INF/neoforge.mods.toml",
        };
        if descriptor {
            ensure!(
                (1..=1048576).contains(&entry.size()),
                "JAR 描述文件大小无效"
            );
            let size = entry.size();
            let mut bytes = Vec::new();
            entry.take(size + 1).read_to_end(&mut bytes)?;
            ensure!(bytes.len() as u64 == size, "JAR 描述文件不完整");
            if target.core == crate::model::ModLoader::Fabric {
                let info: serde_json::Value =
                    serde_json::from_slice(&bytes).context("Fabric 模组描述无效")?;
                ensure!(
                    info["environment"] != "client"
                        && info["id"].as_str().is_some_and(|s| !s.is_empty()),
                    "Fabric 模组仅客户端可用或缺少标识"
                );
            }
            found = true;
        }
    }
    ensure!(found, "JAR 缺少与目标加载器匹配的描述文件");
    Ok(())
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Proof {
    pub task_id: Uuid,
    pub source: String,
    pub project_id: String,
    pub version_id: String,
    pub file_id: String,
    pub name: String,
    pub sha256: String,
    pub identity: String,
}
impl Proof {
    pub fn new(task_id: Uuid, r: &Release, sha256: String, identity: String) -> Self {
        Self {
            task_id,
            source: r.source.clone(),
            project_id: r.project_id.clone(),
            version_id: r.version_id.clone(),
            file_id: r.file_id.clone(),
            name: r.name.clone(),
            sha256,
            identity,
        }
    }
    fn path(store: &Store, t: &Target, id: &str, name: &str) -> PathBuf {
        let directory = state::path_key(&paths::unsuffixed(&t.directory));
        Self::keyed_path(store, &(t.instance_id, directory, id, name))
    }
    fn keyed_path(store: &Store, key: &impl Serialize) -> PathBuf {
        let hash = hex::encode(Sha256::digest(serde_json::to_vec(key).unwrap()));
        store
            .data_root()
            .join("mods")
            .join(format!("file-{hash}.json"))
    }
    pub fn save(&self, store: &Store, t: &Target) -> Result<()> {
        state::persist(
            &Self::path(store, t, &self.identity, &self.name),
            &serde_json::to_vec(self)?,
        )?;
        Ok(())
    }
    pub fn matches(&self, path: &Path) -> Result<bool> {
        if metadata(path)?.is_none() {
            return Ok(false);
        }
        let mut file = open_file(path, false)?;
        Ok(opened_id(&file, path)? == self.identity
            && digest(&mut file, None)? == self.sha256
            && object_id(path)? == self.identity)
    }
}
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Entry {
    pub name: String,
    pub sha256: Option<String>,
    pub installed: Option<Proof>,
}

fn legacy_deployment_tasks(store: &Store, t: &Target) -> [Option<Uuid>; 2] {
    if let Some(task) = t.deployment_task_id {
        return [Some(task), None];
    }
    // 旧部署键保留尾分隔符。先查原写法，再查同一目录的另一种写法。
    let alternate = if t
        .directory
        .to_string_lossy()
        .ends_with(std::path::is_separator)
    {
        paths::unsuffixed(&t.directory)
    } else {
        t.directory.join("")
    };
    [&t.directory, &alternate].map(|dir| store.record(dir).ok()??.task_id?.parse().ok())
}

pub fn inventory(store: &Store, t: &Target, dir: Option<&Directory>) -> Result<Vec<Entry>> {
    let mut list = vec![];
    let Some(dir) = dir else { return Ok(list) };
    // 仅在新键缺失时借用旧部署编号定位凭据，手工实例不要求部署记录存在或有效。
    let legacy_tasks = std::cell::OnceCell::new();
    for entry in fs::read_dir(&dir.path)? {
        let entry = entry?;
        if !entry
            .path()
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("jar"))
        {
            continue;
        }
        ensure!(
            list.len() < 1024,
            "JAR 超过 1024 个，无法完整核对，请整理后重试"
        );
        let name = entry
            .file_name()
            .into_string()
            .map_err(|_| anyhow::anyhow!("JAR 文件名无法表示，不能完整核对"))?;
        let path = entry.path();
        let meta = fs::symlink_metadata(&path)?;
        let mut item = Entry {
            name,
            sha256: None,
            installed: None,
        };
        if meta.is_file() && !paths::redirected(&meta) && meta.len() <= MAX_SIZE {
            let mut f = open_file(&path, false)?;
            let id = opened_id(&f, &path)?;
            let sha = digest(&mut f, None)?;
            ensure!(object_id(&path)? == id, "读取清单时文件已替换，请刷新");
            let mut bytes = state::read_small(&Proof::path(store, t, &id, &item.name))
                .map_err(super::failure)?;
            if bytes.is_none() {
                let tasks = legacy_tasks.get_or_init(|| legacy_deployment_tasks(store, t));
                for binding in tasks.iter().flatten().map(Some).chain([None]) {
                    let path = Proof::keyed_path(store, &(binding, &id, &item.name));
                    bytes = state::read_small(&path).map_err(super::failure)?;
                    if bytes.is_some() {
                        break;
                    }
                }
            }
            if let Some(bytes) = bytes {
                let proof: Proof = serde_json::from_slice(&bytes)?;
                if proof.identity == id && proof.name == item.name && proof.sha256 == sha {
                    item.installed = Some(proof)
                }
            }
            item.sha256 = Some(sha);
        }
        list.push(item);
    }
    dir.verify()?;
    list.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(list)
}
