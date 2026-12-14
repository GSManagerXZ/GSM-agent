use anyhow::{Context, Result, bail, ensure};
use flate2::read::MultiGzDecoder;
use gsm_plugin_manifest::Manifest;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    env::consts::{ARCH, OS},
    fs::{self, File},
    io::{self, BufReader, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    sync::Mutex,
};
use tempfile::TempDir;

pub mod maintenance;
pub mod policy;
mod signature;
mod signing;
pub use signature::{
    RELEASE_SIGNATURE_PATH, ReleasePublicKey, build_public_key, parse_public_key, release_key_id,
    release_public_key_from_pkcs8, sign_release_manifest,
};
pub use signing::sign_archive;

const MANIFEST: &str = "release-manifest.json";
const MAX_COMPRESSED: u64 = 1024 * 1024 * 1024;
const MAX_PAYLOAD: u64 = 2 * 1024 * 1024 * 1024;
const MAX_FILE: u64 = 512 * 1024 * 1024;
const MAX_JSON: u64 = 1024 * 1024;
const MAX_ENTRIES: usize = 4096;
const MAX_PATH: usize = 512;
const MAX_DEPTH: usize = 32;

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ReleaseManifest {
    pub format_version: u32,
    pub os: String,
    pub arch: String,
    pub components: Vec<Component>,
    pub files: Vec<Payload>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Component {
    pub id: String,
    pub kind: String,
    pub version: String,
    pub path: String,
    pub package_digest: Option<String>,
    pub panel_schema: Option<u32>,
    // 调用者只通过 Package::plugin_manifest 读取核验后的插件元数据。
    #[serde(default)]
    plugin_manifest: Option<Manifest>,
    #[serde(default, deserialize_with = "present_boolean")]
    default_selected: Option<bool>,
    pub dependencies: Vec<Dependency>,
    pub files: Vec<Payload>,
}

impl Component {
    pub fn default_selected(&self) -> bool {
        self.default_selected.unwrap_or(true)
    }
}

fn present_boolean<'de, D: serde::Deserializer<'de>>(value: D) -> Result<Option<bool>, D::Error> {
    bool::deserialize(value).map(Some)
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Dependency {
    pub id: String,
    pub ipc_major: Option<u32>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Payload {
    pub path: String,
    pub sha256: String,
}

pub struct Discovery {
    pub packages: Vec<Package>,
    pub rejected: Vec<(PathBuf, String)>,
}

#[derive(Debug)]
pub struct Package {
    path: PathBuf,
    fingerprint: String,
    format: Format,
    manifest: ReleaseManifest,
}

/// 已解析的私有压缩快照，后续只读同一批字节，不依赖来源路径。
#[derive(Debug)]
pub struct PinnedPackage {
    package: Package,
    snapshot: Mutex<File>,
}

/// 只有已检查的根签名封套才能产生此判定；错误绝不是 absent。
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SignatureStatus {
    Verified(String),
    Absent,
}

impl SignatureStatus {
    pub fn key_id(&self) -> Option<&str> {
        match self {
            Self::Verified(id) => Some(id),
            Self::Absent => None,
        }
    }

    pub fn label(&self) -> &'static str {
        match self {
            Self::Verified(_) => "verified",
            Self::Absent => "absent",
        }
    }

    pub fn require(&self, allow_unsigned: bool, only_plugins: bool) -> Result<()> {
        ensure!(
            matches!(self, Self::Verified(_)) || (allow_unsigned && only_plugins),
            "发行包缺少受信所有者签名；只有明确开启本机例外的普通插件才可使用无签名包"
        );
        Ok(())
    }
}

/// 显式要求独立验证发行签名的调用方使用此类型。
#[derive(Debug)]
pub struct VerifiedPackage {
    package: PinnedPackage,
    key_id: String,
}

impl VerifiedPackage {
    pub fn key_id(&self) -> &str {
        &self.key_id
    }
}

impl std::ops::Deref for VerifiedPackage {
    type Target = PinnedPackage;

    fn deref(&self) -> &Self::Target {
        &self.package
    }
}

impl PinnedPackage {
    pub fn fingerprint(&self) -> &str {
        self.package.fingerprint()
    }

    pub fn manifest(&self) -> &ReleaseManifest {
        self.package.manifest()
    }

    pub fn check_target(&self, os: &str, arch: &str) -> Result<()> {
        self.package.check_target(os, arch)
    }

    pub fn plugin_manifest(&self, id: &str) -> Result<Manifest> {
        self.with_snapshot(|file| self.package.plugin_manifest_from(id, file))
    }

    pub fn stage(&self, selected: &[&str]) -> Result<Staged> {
        self.with_snapshot(|file| self.package.stage_from(selected, file))
    }

    pub fn copy_snapshot(&self, mut output: impl Write) -> Result<()> {
        self.with_snapshot(|file| {
            file.rewind()?;
            io::copy(file, &mut output)?;
            Ok(())
        })
    }

    pub fn verify_payloads(&self) -> Result<()> {
        let manifest = self.manifest();
        let mut expected: BTreeMap<_, _> = manifest
            .files
            .iter()
            .chain(manifest.components.iter().flat_map(|c| &c.files))
            .map(|p| (p.path.as_str(), p.sha256.as_str()))
            .collect();
        self.with_snapshot(|file| {
            walk(file, self.package.format, |name, size, data| {
                if let Some(digest) = expected.remove(name) {
                    copy_verified(data, &mut io::sink(), size, MAX_FILE, digest)
                        .with_context(|| format!("载荷 {name} 校验失败"))?;
                }
                Ok(())
            })?;
            ensure!(expected.is_empty(), "归档的载荷不完整");
            Ok(())
        })
    }

    pub fn stage_plugin_for(&self, id: &str, os: &str, arch: &str) -> Result<Staged> {
        self.check_target(os, arch)?;
        self.package.plugin_component(id)?;
        self.stage(&[id])
    }

    fn with_snapshot<T>(&self, read: impl FnOnce(&mut File) -> Result<T>) -> Result<T> {
        // ZIP/TAR 解析会移动文件游标；同一快照只串行读取。
        let mut file = self
            .snapshot
            .lock()
            .map_err(|_| anyhow::anyhow!("包的私有快照不可用"))?;
        read(&mut file)
    }
}

pub struct Staged(TempDir);

impl Staged {
    pub fn path(&self) -> &Path {
        self.0.path()
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Format {
    Zip,
    TarGz,
}

impl Format {
    fn detect(file: &mut File) -> Result<Option<Self>> {
        let mut signature = Vec::with_capacity(4);
        file.take(4).read_to_end(&mut signature)?;
        file.rewind()?;
        Ok(
            if signature.starts_with(b"PK\x03\x04") || signature.starts_with(b"PK\x05\x06") {
                Some(Self::Zip)
            } else if signature.starts_with(b"\x1f\x8b") {
                Some(Self::TarGz)
            } else {
                None
            },
        )
    }

    fn os(self) -> &'static str {
        match self {
            Self::Zip => "windows",
            Self::TarGz => "linux",
        }
    }
}

pub fn discover(directory: &Path) -> Result<Discovery> {
    discover_with(directory, Some((OS, ARCH)))
}

pub fn discover_all(directory: &Path) -> Result<Discovery> {
    discover_with(directory, None)
}

fn discover_with(directory: &Path, target: Option<(&str, &str)>) -> Result<Discovery> {
    let directory = std::path::absolute(directory)?;
    let mut discovery = Discovery {
        packages: Vec::new(),
        rejected: Vec::new(),
    };
    for item in fs::read_dir(&directory)
        .with_context(|| format!("无法扫描包目录 {}", directory.display()))?
    {
        let item = item?;
        if !item.file_type()?.is_file() {
            continue;
        }
        let path = item.path();
        let opened = (|| -> Result<_> {
            let Some((mut snapshot, fingerprint, format)) = snapshot(&path)? else {
                return Ok(None);
            };
            Package::inspect(&path, &mut snapshot, fingerprint, format, target, None)
                .map(|(package, _)| Some(package))
        })();
        match opened {
            Ok(Some(package)) => discovery.packages.push(package),
            Ok(None) => {}
            Err(error) => discovery.rejected.push((path, format!("{error:#}"))),
        }
    }
    discovery.packages.sort_by(|a, b| a.path.cmp(&b.path));
    discovery.rejected.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(discovery)
}

impl Package {
    pub fn open(path: &Path) -> Result<Self> {
        Self::open_with(path, None)
    }

    pub fn open_for(path: &Path, os: &str, arch: &str) -> Result<Self> {
        Self::open_with(path, Some((os, arch)))
    }

    /// 必须有匹配外部受信公钥的发行签名；暂存只使用验信时的私有快照。
    pub fn open_verified(
        path: &Path,
        trusted_keys: &[ReleasePublicKey],
    ) -> Result<VerifiedPackage> {
        Self::open_verified_with(path, None, trusted_keys)
    }

    /// 与 `open_verified` 相同，同时要求发行清单与指定平台、架构匹配。
    pub fn open_verified_for(
        path: &Path,
        os: &str,
        arch: &str,
        trusted_keys: &[ReleasePublicKey],
    ) -> Result<VerifiedPackage> {
        Self::open_verified_with(path, Some((os, arch)), trusted_keys)
    }

    /// 调用方已安全打开并钉住来源文件，不再按路径打开归档。
    pub fn open_verified_file_for(
        mut input: File,
        os: &str,
        arch: &str,
        trusted_keys: &[ReleasePublicKey],
    ) -> Result<VerifiedPackage> {
        ensure!(!trusted_keys.is_empty(), "未配置受信发行公钥");
        let (mut file, fingerprint, format) =
            snapshot_file(&mut input)?.context("不是 ZIP 或 TAR.GZ 离线包")?;
        let (package, key_id) = Self::inspect(
            Path::new("package.archive"),
            &mut file,
            fingerprint,
            format,
            Some((os, arch)),
            Some(trusted_keys),
        )?;
        Ok(VerifiedPackage {
            package: PinnedPackage {
                package,
                snapshot: Mutex::new(file),
            },
            key_id: key_id.context("缺少已验证的发行签名")?,
        })
    }

    fn open_verified_with(
        path: &Path,
        target: Option<(&str, &str)>,
        trusted_keys: &[ReleasePublicKey],
    ) -> Result<VerifiedPackage> {
        ensure!(!trusted_keys.is_empty(), "节点未配置受信发行公钥");
        let (package, key_id) = Self::open_pinned(path, target, Some(trusted_keys))?;
        Ok(VerifiedPackage {
            package,
            key_id: key_id.context("缺少已验证的发行签名")?,
        })
    }

    /// 对同一归档快照区分有效签名与完全缺失；存在但无效的封套直接失败。
    pub fn open_classified_for(
        path: &Path,
        os: &str,
        arch: &str,
        trusted_key: &ReleasePublicKey,
    ) -> Result<(PinnedPackage, SignatureStatus)> {
        let (package, key_id) = Self::open_pinned(
            path,
            Some((os, arch)),
            Some(std::slice::from_ref(trusted_key)),
        )?;
        Ok((
            package,
            key_id.map_or(SignatureStatus::Absent, SignatureStatus::Verified),
        ))
    }

    /// 仅做元数据读取或已明确由其他边界授权的内部操作，不用于接受新安装。
    pub fn open_pinned_for(path: &Path, os: &str, arch: &str) -> Result<PinnedPackage> {
        Self::open_pinned(path, Some((os, arch)), None).map(|(package, _)| package)
    }

    fn open_pinned(
        path: &Path,
        target: Option<(&str, &str)>,
        trusted_keys: Option<&[ReleasePublicKey]>,
    ) -> Result<(PinnedPackage, Option<String>)> {
        let path = std::path::absolute(path)?;
        let (mut file, fingerprint, format) =
            snapshot(&path)?.context("不是 ZIP 或 TAR.GZ 离线包")?;
        let (package, key_id) =
            Self::inspect(&path, &mut file, fingerprint, format, target, trusted_keys)?;
        Ok((
            PinnedPackage {
                package,
                snapshot: Mutex::new(file),
            },
            key_id,
        ))
    }

    fn open_with(path: &Path, target: Option<(&str, &str)>) -> Result<Self> {
        let path = std::path::absolute(path)?;
        let (mut file, fingerprint, format) =
            snapshot(&path)?.context("不是 ZIP 或 TAR.GZ 离线包")?;
        Self::inspect(&path, &mut file, fingerprint, format, target, None)
            .map(|(package, _)| package)
            .with_context(|| format!("无法识别离线包 {}", path.display()))
    }

    fn inspect(
        path: &Path,
        file: &mut File,
        fingerprint: String,
        format: Format,
        target: Option<(&str, &str)>,
        trusted_keys: Option<&[ReleasePublicKey]>,
    ) -> Result<(Self, Option<String>)> {
        let mut files = Vec::new();
        let mut envelope = None;
        let catalog = walk(file, format, |name, size, data| {
            if name == MANIFEST {
                ensure!(size <= MAX_JSON, "发行清单超过大小上限");
                data.take(MAX_JSON + 1).read_to_end(&mut files)?;
                ensure!(files.len() as u64 == size, "发行清单实际大小不符");
            } else if name == RELEASE_SIGNATURE_PATH {
                let mut bytes = Vec::new();
                data.take(signature::MAX_SIGNATURE_JSON + 1)
                    .read_to_end(&mut bytes)?;
                ensure!(bytes.len() as u64 == size, "发行签名实际大小不符");
                envelope = Some(bytes);
            }
            Ok(())
        })?;
        ensure!(
            catalog.files.contains(MANIFEST),
            "缺少包根发行清单 {MANIFEST}"
        );
        let key_id = trusted_keys
            .zip(envelope.as_deref())
            .map(|(keys, envelope)| signature::verify(&files, envelope, keys))
            .transpose()?;
        let manifest: ReleaseManifest =
            serde_json::from_slice(&files).context("发行清单 JSON 无效")?;
        ensure!(
            matches!(manifest.format_version, 1..=3),
            "不支持的发行清单版本：{}",
            manifest.format_version
        );
        ensure!(manifest.os == format.os(), "归档格式与清单目标系统不符");
        ensure!(valid_id(&manifest.arch), "发行包的架构字段无效");
        if let Some((os, arch)) = target {
            match_target(&manifest, os, arch)?;
        }
        validate_inventory(&manifest, &catalog)?;
        Ok((
            Self {
                path: path.to_owned(),
                fingerprint,
                format,
                manifest,
            },
            key_id,
        ))
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn fingerprint(&self) -> &str {
        &self.fingerprint
    }

    pub fn manifest(&self) -> &ReleaseManifest {
        &self.manifest
    }

    /// 读取受载荷 SHA-256 和 packageDigest 核验的清单；不会解出或执行 Worker。
    /// Worker 的实际载荷摘要在暂存时核验。
    pub fn plugin_manifest(&self, id: &str) -> Result<Manifest> {
        self.plugin_manifest_from(id, &mut self.verified_snapshot()?)
    }

    fn plugin_manifest_from(&self, id: &str, file: &mut File) -> Result<Manifest> {
        let component = self.plugin_component(id)?;
        let payload_path = format!("{}/plugin.json", component.path);
        let payload = component
            .files
            .iter()
            .find(|p| p.path == payload_path)
            .context("缺少插件清单载荷")?;
        let mut bytes = Vec::new();
        walk(file, self.format, |name, size, input| {
            if name == payload_path {
                copy_verified(input, &mut bytes, size, MAX_JSON, &payload.sha256)
                    .with_context(|| format!("插件 {id} 清单载荷校验失败"))?;
            }
            Ok(())
        })?;
        validate_plugin(&bytes, component, &self.manifest)
    }

    pub fn stage_plugin_for(&self, id: &str, os: &str, arch: &str) -> Result<Staged> {
        match_target(&self.manifest, os, arch)?;
        self.plugin_component(id)?;
        self.stage(&[id])
    }

    pub fn check_target(&self, os: &str, arch: &str) -> Result<()> {
        match_target(&self.manifest, os, arch)
    }

    fn plugin_component(&self, id: &str) -> Result<&Component> {
        self.manifest
            .components
            .iter()
            .find(|c| c.id == id && c.kind == "plugin")
            .with_context(|| format!("发行包中没有插件 {id}"))
    }

    fn verified_snapshot(&self) -> Result<File> {
        let (file, fingerprint, format) =
            snapshot(&self.path)?.context("扫描后发行包已改变；请重新选择")?;
        ensure!(
            fingerprint == self.fingerprint && format == self.format,
            "扫描后发行包已改变；请重新选择"
        );
        Ok(file)
    }

    pub fn stage(&self, selected: &[&str]) -> Result<Staged> {
        self.stage_from(selected, &mut self.verified_snapshot()?)
    }

    fn stage_from(&self, selected: &[&str], file: &mut File) -> Result<Staged> {
        ensure!(!selected.is_empty(), "没有选择待暂存的组件");
        let mut ids = BTreeSet::new();
        let mut wanted = BTreeMap::new();
        let mut components = Vec::new();
        for &id in selected {
            ensure!(ids.insert(id), "重复选择组件 {id}");
            let component = self
                .manifest
                .components
                .iter()
                .find(|c| c.id == id)
                .with_context(|| format!("发行包中没有组件 {id}"))?;
            for payload in &component.files {
                wanted.insert(payload.path.as_str(), payload.sha256.as_str());
            }
            components.push(component);
        }
        // 仅写新建的临时目录，暂存失败即释放。这里不接触任何已安装文件。
        let dir = tempfile::Builder::new()
            .prefix("gsm-stage-")
            .tempdir()
            .context("无法创建私有暂存目录")?;
        let mut staged_bytes = 0;
        walk(file, self.format, |name, size, data| {
            if let Some(expected) = wanted.remove(name) {
                let path = dir.path().join(name);
                fs::create_dir_all(path.parent().context("缺少暂存父目录")?)?;
                let mut output = File::options()
                    .write(true)
                    .create_new(true)
                    .open(&path)
                    .with_context(|| format!("无法新建暂存文件 {name}"))?;
                let limit = if name.ends_with("/plugin.json") {
                    MAX_JSON
                } else {
                    MAX_FILE
                };
                staged_bytes += copy_verified(data, &mut output, size, limit, expected)
                    .with_context(|| format!("校验或暂存载荷 {name} 失败"))?;
            }
            Ok(())
        })?;
        ensure!(
            wanted.is_empty() && staged_bytes <= MAX_PAYLOAD,
            "暂存载荷不完整或超过总量上限"
        );
        for component in components {
            let path = if component.kind == "plugin" {
                let plugin_dir = dir.path().join(&component.path);
                let bytes = fs::read(plugin_dir.join("plugin.json"))?;
                let manifest = validate_plugin(&bytes, component, &self.manifest)?;
                plugin_dir.join(manifest.entry)
            } else {
                dir.path().join(&component.path)
            };
            set_executable(&path)?;
        }
        Ok(Staged(dir))
    }
}

// 列出和暂存各使用一份私有快照；暂存只读取重新算过指纹的快照，不再次打开原包。
fn snapshot(path: &Path) -> Result<Option<(File, String, Format)>> {
    let context = || format!("无法读取本地包 {}", path.display());
    let regular = |metadata: &fs::Metadata| {
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt;
            if metadata.file_attributes() & 0x400 != 0 {
                return false;
            }
        }
        metadata.is_file()
    };
    ensure!(
        regular(&fs::symlink_metadata(path).with_context(context)?),
        "包路径不是普通文件"
    );
    let mut input = File::open(path).with_context(context)?;
    ensure!(
        regular(&input.metadata().with_context(context)?),
        "包路径不是普通文件"
    );
    snapshot_file(&mut input)
}

fn snapshot_file(input: &mut File) -> Result<Option<(File, String, Format)>> {
    let meta = input.metadata()?;
    ensure!(meta.is_file(), "包来源不是普通文件");
    let Some(format) = Format::detect(input)? else {
        return Ok(None);
    };
    ensure!(meta.len() <= MAX_COMPRESSED, "压缩包超过大小上限");
    let mut private = tempfile::tempfile().context("无法创建离线包私有快照")?;
    let mut hash = Sha256::new();
    let mut bounded = input.take(MAX_COMPRESSED + 1);
    let mut buffer = [0u8; 64 * 1024];
    let mut copied = 0;
    loop {
        let read = bounded.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        copied += read as u64;
        ensure!(copied <= MAX_COMPRESSED, "压缩包超过实际读取量上限");
        hash.update(&buffer[..read]);
        private.write_all(&buffer[..read])?;
    }
    private.rewind()?;
    ensure!(
        Format::detect(&mut private)? == Some(format),
        "读取期间包格式发生变化"
    );
    Ok(Some((private, format!("{:x}", hash.finalize()), format)))
}

fn copy_verified(
    input: &mut dyn Read,
    output: &mut dyn Write,
    size: u64,
    limit: u64,
    expected: &str,
) -> Result<u64> {
    ensure!(size <= limit, "载荷超过单文件大小上限");
    let mut buffer = [0u8; 64 * 1024];
    let mut read_total = 0;
    let mut hash = Sha256::new();
    let mut bounded = input.take(size + 1);
    loop {
        let read = bounded.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        read_total += read as u64;
        ensure!(read_total <= size, "载荷实际解压大小超出声明值");
        hash.update(&buffer[..read]);
        output.write_all(&buffer[..read])?;
    }
    ensure!(read_total == size, "载荷实际解压大小与声明值不符");
    ensure!(
        format!("{:x}", hash.finalize()) == expected,
        "载荷 SHA-256 不符"
    );
    Ok(read_total)
}

fn segment(value: &str) -> bool {
    let stem = value
        .split('.')
        .next()
        .unwrap_or_default()
        .to_ascii_uppercase();
    !value.is_empty()
        && value.len() <= 255
        && !value.ends_with('.')
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b".-_".contains(&b))
        && !matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        && !(stem.len() == 4
            && (stem.starts_with("COM") || stem.starts_with("LPT"))
            && stem.as_bytes()[3].is_ascii_digit())
}

fn safe_path(value: &str) -> Result<()> {
    // R1 名称是可移植 ASCII。拒绝而非清洗路径，避免大小写、短文件名、设备名和 ADS 别名。
    ensure!(
        value.len() <= MAX_PATH
            && value.split('/').count() <= MAX_DEPTH
            && value.split('/').all(segment),
        "归档内存在非规范路径：{value:?}"
    );
    Ok(())
}

fn valid_id(value: &str) -> bool {
    segment(value) && value.len() <= 120 && value.as_bytes()[0].is_ascii_alphanumeric()
}

fn valid_version(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 100
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b".-_+".contains(&b))
}

fn match_target(manifest: &ReleaseManifest, os: &str, arch: &str) -> Result<()> {
    ensure!(
        manifest.os == os && manifest.arch == arch,
        "发行包面向 {}/{}，本机需要 {os}/{arch}",
        manifest.os,
        manifest.arch
    );
    Ok(())
}

fn valid_digest(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

#[derive(Default)]
struct Catalog {
    names: BTreeMap<String, (String, bool)>,
    files: BTreeSet<String>,
    dirs: BTreeSet<String>,
    entries: usize,
    size: u64,
}

impl Catalog {
    fn add(&mut self, name: &str, dir: bool, size: u64) -> Result<()> {
        safe_path(name)?;
        if name
            .split('/')
            .next()
            .is_some_and(|root| root.eq_ignore_ascii_case(RELEASE_SIGNATURE_PATH))
        {
            ensure!(
                name == RELEASE_SIGNATURE_PATH && !dir,
                "发行签名必须是使用准确名称的归档根普通文件"
            );
            ensure!(
                (1..=signature::MAX_SIGNATURE_JSON).contains(&size),
                "发行签名条目为空或超过大小上限"
            );
        }
        self.entries += 1;
        ensure!(self.entries <= MAX_ENTRIES, "归档条目超过数量上限");
        ensure!(
            size <= MAX_FILE && (!dir || size == 0),
            "条目大小无效：{name}"
        );
        self.size += size;
        ensure!(self.size <= MAX_PAYLOAD, "归档声明的载荷超过总量上限");
        for parent in name.match_indices('/').map(|(offset, _)| &name[..offset]) {
            self.record(parent, true)?;
        }
        self.record(name, dir)?;
        ensure!(
            if dir {
                self.dirs.insert(name.to_owned())
            } else {
                self.files.insert(name.to_owned())
            },
            "归档存在重复条目：{name}"
        );
        Ok(())
    }

    fn record(&mut self, name: &str, dir: bool) -> Result<()> {
        let existing = self
            .names
            .entry(name.to_ascii_lowercase())
            .or_insert_with(|| (name.to_owned(), dir));
        ensure!(
            existing.0 == name && existing.1 == dir,
            "路径大小写别名或文件与目录冲突：{:?} / {name:?}",
            existing.0
        );
        Ok(())
    }
}

fn validate_inventory(manifest: &ReleaseManifest, catalog: &Catalog) -> Result<()> {
    let mut expected = BTreeSet::from([MANIFEST.to_owned()]);
    if catalog.files.contains(RELEASE_SIGNATURE_PATH) {
        expected.insert(RELEASE_SIGNATURE_PATH.to_owned());
    }
    let mut ids = BTreeSet::new();
    let mut allowed_dirs = BTreeSet::new();
    ensure!(!manifest.components.is_empty(), "发行清单没有组件");
    let mut register = |payload: &Payload| -> Result<()> {
        safe_path(&payload.path)?;
        ensure!(
            valid_digest(&payload.sha256),
            "载荷摘要格式无效：{}",
            payload.path
        );
        ensure!(
            expected.insert(payload.path.clone()),
            "清单重复声明载荷：{}",
            payload.path
        );
        for (offset, _) in payload.path.match_indices('/') {
            allowed_dirs.insert(payload.path[..offset].to_owned());
        }
        Ok(())
    };
    for component in &manifest.components {
        let id = &component.id;
        ensure!(
            valid_id(id) && ids.insert(id.to_ascii_lowercase()),
            "组件 ID 无效或重复：{id:?}"
        );
        ensure!(valid_version(&component.version), "组件 {id} 的版本无效");
        ensure!(
            component.default_selected.is_none()
                || (manifest.format_version >= 2 && component.kind == "plugin"),
            "只有 v2 及以上的插件组件可声明 defaultSelected：{id}"
        );
        ensure!(
            if component.kind == "panel" {
                manifest.format_version == 3 && component.panel_schema.is_some_and(|v| v > 0)
            } else {
                component.panel_schema.is_none()
            },
            "只有 v3 的面板组件须声明有效的 panelSchema：{id}"
        );
        match component.kind.as_str() {
            "agent" | "devClient" | "panel" => {
                let expected_id = match component.kind.as_str() {
                    "agent" => "gsm-agent",
                    "devClient" => "gsm-dev-client",
                    _ => "gsm-panel",
                };
                let suffix = if manifest.os == "windows" { ".exe" } else { "" };
                ensure!(
                    id == expected_id
                        && component.path == format!("bin/{expected_id}{suffix}")
                        && component.package_digest.is_none()
                        && component.plugin_manifest.is_none()
                        && component.dependencies.is_empty()
                        && component.files.len() == 1
                        && component.files[0].path == component.path,
                    "系统组件 {id} 的编号、入口或载荷不符"
                );
            }
            "fileExecutor" => {
                ensure!(
                    manifest.format_version >= 2
                        && manifest.os == "linux"
                        && manifest.arch == "x86_64"
                        && id == "gsm-file-executor"
                        && component.path == "bin/gsm-file-executor"
                        && component.package_digest.is_none()
                        && component.plugin_manifest.is_none()
                        && component.dependencies.is_empty()
                        && component.files.len() == 1
                        && component.files[0].path == component.path,
                    "文件执行器组件编号、平台或载荷不符"
                );
            }
            "plugin" => {
                ensure!(
                    !id.eq_ignore_ascii_case("gsm-agent")
                        && !id.eq_ignore_ascii_case("gsm-dev-client")
                        && !id.eq_ignore_ascii_case("gsm-panel")
                        && component.path == format!("plugins/{id}")
                        && component
                            .package_digest
                            .as_deref()
                            .is_some_and(valid_digest),
                    "插件 {id} 的路径或包摘要无效"
                );
                ensure!(
                    component.dependencies.len() == 1
                        && component.dependencies[0].id == "gsm-agent"
                        && component.dependencies[0]
                            .ipc_major
                            .is_some_and(|major| major > 0),
                    "插件 {id} 必须声明有效的 Agent IPC 依赖"
                );
                let prefix = format!("{}/", component.path);
                ensure!(
                    component.files.len() == 2
                        && component
                            .files
                            .iter()
                            .any(|p| p.path == format!("{prefix}plugin.json"))
                        && component
                            .files
                            .iter()
                            .all(|p| p.path.strip_prefix(&prefix).is_some_and(segment)),
                    "插件 {id} 必须包含插件清单和单一入口文件"
                );
            }
            _ => bail!("不支持的组件类型：{:?}", component.kind),
        }
        for payload in &component.files {
            register(payload)?;
        }
    }
    if manifest.os == "linux" && ids.contains("file.manager") {
        ensure!(
            manifest.components.iter().any(|c| c.kind == "fileExecutor"),
            "Linux 文件管理发行包缺少独立文件执行器载荷"
        );
    }
    for payload in &manifest.files {
        ensure!(!payload.path.split('/').next().is_some_and(|p| p.eq_ignore_ascii_case("bin") || p.eq_ignore_ascii_case("plugins")),
            "公共文件不能占用组件载荷位置：{}", payload.path);
        register(payload)?;
    }
    ensure!(
        expected == catalog.files,
        "发行清单与压缩包载荷不一致（缺少：{}；未声明：{}）",
        expected
            .difference(&catalog.files)
            .next()
            .map(String::as_str)
            .unwrap_or("无"),
        catalog
            .files
            .difference(&expected)
            .next()
            .map(String::as_str)
            .unwrap_or("无")
    );
    ensure!(
        catalog.dirs.is_subset(&allowed_dirs),
        "归档含未声明载荷的目录"
    );
    Ok(())
}

fn validate_plugin(
    bytes: &[u8],
    component: &Component,
    release: &ReleaseManifest,
) -> Result<Manifest> {
    let manifest: Manifest = serde_json::from_slice(bytes)
        .with_context(|| format!("插件 {} 的清单无效", component.id))?;
    manifest
        .validate_metadata()
        .with_context(|| format!("插件 {} 的清单元数据无效", component.id))?;
    ensure!(
        manifest.plugin_id == component.id
            && manifest.version == component.version
            && manifest.os == release.os
            && manifest.arch == release.arch
            && component.dependencies[0].ipc_major == Some(manifest.ipc_major)
            && valid_id(&manifest.entry)
            && !manifest.entry.eq_ignore_ascii_case("plugin.json"),
        "插件 {} 的内层清单与发行声明不符",
        component.id
    );
    let rel = format!("{}/{}", component.path, manifest.entry);
    let entry = component
        .files
        .iter()
        .find(|p| p.path == rel)
        .context("插件清单入口未在组件载荷中声明")?;
    ensure!(
        component.package_digest.as_deref() == Some(&plugin_digest(&manifest, &entry.sha256)?),
        "插件 {} 的 packageDigest 与宿主算法不符",
        component.id
    );
    if let Some(mirror) = &component.plugin_manifest {
        ensure!(
            mirror == &manifest,
            "插件 {} 的外层清单镜像与内层不一致",
            component.id
        );
    }
    Ok(manifest)
}

/// 使用宿主格式：按字段声明顺序序列化的紧凑 JSON，后接入口 SHA-256 十六进制文本。
pub fn plugin_digest(manifest: &Manifest, entry_sha256: &str) -> Result<String> {
    let mut hash = Sha256::new();
    hash.update(serde_json::to_vec(manifest)?);
    hash.update(entry_sha256.as_bytes());
    Ok(format!("{:x}", hash.finalize()))
}

fn set_executable(_path: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(_path, fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

fn walk(
    file: &mut File,
    format: Format,
    mut visit: impl FnMut(&str, u64, &mut dyn Read) -> Result<()>,
) -> Result<Catalog> {
    file.rewind()?;
    match format {
        Format::Zip => walk_zip(file, &mut visit),
        Format::TarGz => walk_tar(file, &mut visit),
    }
}

type Visitor<'a> = dyn FnMut(&str, u64, &mut dyn Read) -> Result<()> + 'a;

// ZIP crate 会在中央目录索引中覆盖同名记录。先约束 R1 的单卷 ZIP32 结构、逐项核对本地头，
// 再检查原始计数与库可见条目数量，防止重复名、额外/交叠数据被库静默隐藏。
fn zip_index(file: &mut File) -> Result<(usize, u64)> {
    let length = file.seek(SeekFrom::End(0))?;
    ensure!(length >= 22, "ZIP 缺少尾记录");
    let mut end = [0u8; 22];
    file.seek(SeekFrom::End(-22))?;
    file.read_exact(&mut end)?;
    let count = usize::from(le16(&end[10..]));
    let start = u64::from(le32(&end[16..]));
    ensure!(
        &end[..4] == b"PK\x05\x06"
            && end[4..8] == [0; 4]
            && end[8..10] == end[10..12]
            && end[20..] == [0; 2]
            && count <= MAX_ENTRIES
            && start + u64::from(le32(&end[12..])) == length - 22,
        "ZIP 尾记录不是受支持的 R1 单卷格式，或条目过多"
    );
    let mut local_ranges = Vec::with_capacity(count);
    file.seek(SeekFrom::Start(start))?;
    for _ in 0..count {
        let mut central = [0u8; 46];
        file.read_exact(&mut central)?;
        let flags = le16(&central[8..]);
        let name_len = usize::from(le16(&central[28..]));
        let local_start = u64::from(le32(&central[42..]));
        ensure!(
            &central[..4] == b"PK\x01\x02"
                && flags & !0x0806 == 0
                && central[30..36] == [0; 6]
                && (1..=MAX_PATH + 1).contains(&name_len)
                && le32(&central[38..]) & 0x400 == 0,
            "ZIP 含不支持的标志、链接或扩展条目"
        );
        let mut name = vec![0; name_len];
        file.read_exact(&mut name)?;
        let next = file.stream_position()?;
        ensure!(
            next <= length - 22 && local_start < start,
            "ZIP 条目范围无效"
        );
        file.seek(SeekFrom::Start(local_start))?;
        let mut local = [0u8; 30];
        file.read_exact(&mut local)?;
        ensure!(
            &local[..4] == b"PK\x03\x04"
                && local[6..26] == central[8..28]
                && usize::from(le16(&local[26..])) == name_len
                && le16(&local[28..]) == 0,
            "ZIP 的本地条目头与中央目录不一致"
        );
        let mut local_name = vec![0; name_len];
        file.read_exact(&mut local_name)?;
        ensure!(local_name == name, "ZIP 的本地路径与中央目录不一致");
        let end = file.stream_position()? + u64::from(le32(&central[20..]));
        ensure!(end <= start, "ZIP 载荷越出条目区域");
        local_ranges.push((local_start, end));
        file.seek(SeekFrom::Start(next))?;
    }
    ensure!(
        file.stream_position()? == length - 22,
        "ZIP 中央目录实际大小不符"
    );
    local_ranges.sort_unstable();
    let mut cursor = 0;
    for (local_start, end) in local_ranges {
        ensure!(local_start == cursor, "ZIP 含未索引或重叠的本地条目");
        cursor = end;
    }
    ensure!(cursor == start, "ZIP 含未索引的本地数据");
    Ok((count, start))
}

fn le16(bytes: &[u8]) -> u16 {
    u16::from_le_bytes([bytes[0], bytes[1]])
}

fn le32(bytes: &[u8]) -> u32 {
    u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])
}

fn walk_zip(file: &mut File, visit: &mut Visitor<'_>) -> Result<Catalog> {
    let (count, start) = zip_index(file)?;
    let mut zip = zip::ZipArchive::new(BufReader::new(file)).context("ZIP 索引无效")?;
    ensure!(
        zip.len() == count && zip.central_directory_start() == start,
        "ZIP 存在同名或未索引条目"
    );
    let mut catalog = Catalog::default();
    for index in 0..count {
        let mut entry = zip.by_index(index)?;
        let raw = std::str::from_utf8(entry.name_raw()).context("ZIP 条目名称不是 UTF-8")?;
        let dir = raw.ends_with('/');
        let name = raw.strip_suffix('/').unwrap_or(raw).to_owned();
        let mode = entry.unix_mode().unwrap_or_default() & 0o170000;
        ensure!(
            mode == 0 || (dir && mode == 0o040000) || (!dir && mode == 0o100000),
            "ZIP 含链接或特殊条目：{name:?}"
        );
        // 目录不得隐藏压缩数据；正常的空 Deflate 目录也要读到 EOF 验证。
        let size = entry.size();
        catalog.add(&name, dir, size)?;
        if dir {
            ensure!(entry.read(&mut [0])? == 0, "ZIP 目录包含载荷：{name}");
        } else {
            visit(&name, size, &mut entry)?;
        }
    }
    Ok(catalog)
}

struct TarBudget<R> {
    inner: R,
    used: u64,
    max: u64,
}

impl<R: Read> Read for TarBudget<R> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let bound = buffer.len().min((self.max - self.used + 1) as usize);
        let read = self.inner.read(&mut buffer[..bound])?;
        if read as u64 > self.max - self.used {
            return Err(io::Error::other("TAR.GZ 超过实际解压总量上限"));
        }
        self.used += read as u64;
        Ok(read)
    }
}

fn walk_tar(file: &mut File, visit: &mut Visitor<'_>) -> Result<Catalog> {
    let input = TarBudget {
        inner: MultiGzDecoder::new(BufReader::new(file)),
        used: 0,
        max: MAX_PAYLOAD + 32 * 1024 * 1024,
    };
    let mut archive = tar::Archive::new(input);
    let mut catalog = Catalog::default();
    let mut long_name = None;
    let mut offset = 0u64;
    // 不让解析器自动应用 PAX 或稀疏文件扩展；只处理 R1 构建器会写的 GNU 长路径。
    for entry in archive.entries()?.raw(true) {
        let mut entry = entry?;
        let size = entry.size();
        ensure!(size <= MAX_FILE, "TAR 单文件超过大小上限");
        offset += 512 + size.div_ceil(512) * 512;
        let header = entry.header();
        let kind = header.entry_type();
        let unambiguous = |bytes: &[u8]| {
            bytes
                .iter()
                .position(|&b| b == 0)
                .is_none_or(|end| bytes[end..].iter().all(|&b| b == 0))
        };
        ensure!(
            unambiguous(&header.as_old().name)
                && header.as_ustar().is_none_or(|h| unambiguous(&h.prefix)),
            "TAR 头部包含不一致的路径字节"
        );
        ensure!(
            header.as_old().linkname.iter().all(|&b| b == 0),
            "TAR 条目包含链接目标"
        );
        if kind.is_gnu_longname() {
            ensure!(
                long_name.is_none() && (2..=MAX_PATH as u64 + 2).contains(&size),
                "TAR 长路径记录无效"
            );
            let mut bytes = Vec::new();
            entry.read_to_end(&mut bytes)?;
            ensure!(bytes.pop() == Some(0), "TAR 长路径缺少结束标记");
            long_name = Some(bytes);
            continue;
        }
        ensure!(
            kind.is_file() || kind.is_dir(),
            "TAR 含链接、稀疏文件或特殊条目"
        );
        let dir = kind.is_dir();
        let short = entry.path_bytes();
        let raw = if let Some(long) = long_name.take() {
            ensure!(
                long.len() > header.as_old().name.len()
                    && !short.is_empty()
                    && long.starts_with(short.as_ref()),
                "TAR 长路径与文件头不一致"
            );
            std::borrow::Cow::Owned(long)
        } else {
            short
        };
        let text = std::str::from_utf8(&raw).context("TAR 条目名称不是 UTF-8")?;
        let name = if dir {
            text.strip_suffix('/').unwrap_or(text)
        } else {
            text
        }
        .to_owned();
        catalog.add(&name, dir, size)?;
        if !dir {
            visit(&name, size, &mut entry)?;
            io::copy(&mut entry, &mut io::sink())?;
        }
    }
    let mut input = archive.into_inner();
    ensure!(
        long_name.is_none() && input.used == offset + 512,
        "TAR 缺少结束块或载荷不完整"
    );
    let mut second = [0; 512];
    input
        .read_exact(&mut second)
        .context("TAR 缺少第二个结束块")?;
    ensure!(second == [0; 512], "TAR 结束块后含未声明数据");
    let mut buf = [0; 8192];
    loop {
        let count = input.read(&mut buf)?;
        if count == 0 {
            break;
        }
        ensure!(
            buf[..count].iter().all(|&byte| byte == 0),
            "TAR 尾部含未声明数据"
        );
    }
    Ok(catalog)
}

#[cfg(test)]
mod tests;
