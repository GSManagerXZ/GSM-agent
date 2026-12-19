mod go;
mod panel;
mod store;

pub use panel::{PanelBuild, build_panel, panel_root};

use crate::signing::Development;
use anyhow::{Context, Result, bail, ensure};
use flate2::{Compression, write::GzEncoder};
use gsm_plugin_manifest::{Dependency as PluginDependency, Manifest, Target};
use gsm_release_package::{
    Package, RELEASE_SIGNATURE_PATH, ReleasePublicKey, VerifiedPackage, parse_public_key,
    release_public_key_from_pkcs8, sign_archive, sign_release_manifest,
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    env::consts::{ARCH, EXE_SUFFIX, OS},
    fs::{self, File},
    io::{self, BufReader, Read},
    path::{Path, PathBuf},
    process::Command,
};

pub(crate) const SIGNING_KEY_ENV: &str = "GSM_RELEASE_SIGNING_KEY";
pub(crate) const PUBLIC_KEY_ENV: &str = "GSM_RELEASE_PUBLIC_KEY_HEX";
const RELEASE_MANIFEST_PATH: &str = "release-manifest.json";
pub(crate) const MAX_SIGNING_KEY_BYTES: u64 = 4096;
const PACKAGE_README: &str = "GSManager 4.0 安装与使用说明\n\n本离线包由统一安装入口读取。面向用户的安装、更新、回退、节点和插件操作见公开文档：\nhttps://gsmanagerxz.github.io/GSM-Docs/docs/deploy/\nAgent 插件开发说明：\nhttps://gsmanagerxz.github.io/GSM-Docs/docs/agent-dev/\n\n请将安装入口和离线包保留在同一目录，不要手工解压内层包。具体可用组件和插件以本包的平台、架构及清单为准。\n";

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Probe {
    pub action: String,
    pub input: serde_json::Value,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Plugin {
    pub id: String,
    package: Option<String>,
    go_module: Option<String>,
    binary: String,
    pub version: String,
    pub probe: Option<Probe>,
    pub name: Option<String>,
    pub description: Option<String>,
    pub default_enabled: Option<bool>,
    default_selected: Option<bool>,
    #[serde(default)]
    pub supported_targets: Vec<Target>,
    #[serde(default)]
    pub dependencies: Vec<PluginDependency>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    platform_dependencies: BTreeMap<String, Vec<PluginDependency>>,
    pub agent_version_requirement: Option<String>,
}

impl Plugin {
    pub fn default_selected(&self) -> bool {
        self.default_selected.unwrap_or(true)
    }

    fn manifest(&self, os: &str, arch: &str) -> Manifest {
        Manifest {
            plugin_id: self.id.clone(),
            version: self.version.clone(),
            os: os.into(),
            arch: arch.into(),
            entry: executable(&self.binary),
            ipc_major: 1,
            name: self.name.clone(),
            description: self.description.clone(),
            default_enabled: if self.id == "file.manager" {
                Some(os == "windows")
            } else {
                self.default_enabled
            },
            supported_targets: self.supported_targets.clone(),
            dependencies: self
                .dependencies
                .iter()
                .chain(self.platform_dependencies.get(os).into_iter().flatten())
                .cloned()
                .collect(),
            agent_version_requirement: self.agent_version_requirement.clone(),
        }
    }

    fn target_issue(&self, os: &str, arch: &str) -> Option<String> {
        if self.supported_targets.is_empty()
            || self
                .supported_targets
                .iter()
                .any(|t| t.os == os && t.arch == arch)
        {
            return None;
        }
        let targets = self
            .supported_targets
            .iter()
            .map(|t| format!("{}/{}", t.os, t.arch))
            .collect::<Vec<_>>();
        Some(format!(
            "目标 {os}/{arch} 不在支持列表中（{}）",
            targets.join("、")
        ))
    }
}

#[derive(Deserialize)]
struct BuildManifest {
    plugins: Vec<Plugin>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Component {
    pub id: String,
    pub kind: String,
    pub version: String,
    pub path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub package_digest: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub panel_schema: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plugin_manifest: Option<Manifest>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_selected: Option<bool>,
    pub dependencies: Vec<Dependency>,
    pub files: Vec<Payload>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Dependency {
    id: String,
    ipc_major: Option<u32>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Payload {
    pub path: String,
    pub sha256: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ReleaseManifest<'a> {
    format_version: u32,
    os: &'static str,
    arch: &'static str,
    components: &'a [Component],
    files: Vec<Payload>,
}

pub struct Selection {
    pub agent: bool,
    pub client: bool,
    pub plugins: Vec<Plugin>,
}

impl Selection {
    pub fn all(plugins: Vec<Plugin>) -> Self {
        Self {
            agent: true,
            client: true,
            plugins,
        }
    }
}

pub struct Release {
    pub stage: PathBuf,
    pub archive: PathBuf,
    pub archive_sha256: String,
    pub setup_entry: PathBuf,
    pub components: Vec<Component>,
}

impl Release {
    pub fn verify_for_development(&self, public: &ReleasePublicKey) -> Result<VerifiedPackage> {
        let package = Package::open_verified_for(&self.archive, OS, ARCH, &[*public])
            .context("应用本地开发归档前必须通过受信所有者签名；未应用更新")?;
        ensure!(
            package.fingerprint() == self.archive_sha256,
            "本次构建的归档在发布后发生变化；未应用更新"
        );
        package.verify_payloads()?;
        Ok(package)
    }
}

pub fn read_json<T: DeserializeOwned>(path: &Path) -> Result<T> {
    let file = File::open(path).with_context(|| format!("无法打开 {}", path.display()))?;
    serde_json::from_reader(BufReader::new(file))
        .with_context(|| format!("无效 JSON：{}", path.display()))
}

pub fn write_json(path: &Path, value: &impl Serialize) -> Result<()> {
    use std::io::Write;
    let mut file = tempfile::NamedTempFile::new_in(path.parent().context("JSON 目标缺少目录")?)?;
    serde_json::to_writer_pretty(&mut file, value)?;
    file.write_all(b"\n")?;
    file.as_file().sync_all()?;
    file.persist(path)
        .with_context(|| format!("无法保存 {}", path.display()))?;
    Ok(())
}

pub fn digest(path: &Path) -> Result<String> {
    let mut input = BufReader::new(
        File::open(path).with_context(|| format!("无法读取载荷 {}", path.display()))?,
    );
    let mut sha = Sha256::new();
    io::copy(&mut input, &mut sha)?;
    Ok(format!("{:x}", sha.finalize()))
}

fn segment(value: &str) -> bool {
    !value.is_empty()
        && value != "."
        && value != ".."
        && !value.ends_with('.')
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
        && !matches!(
            value
                .split('.')
                .next()
                .unwrap_or("")
                .to_ascii_uppercase()
                .as_str(),
            "CON"
                | "PRN"
                | "AUX"
                | "NUL"
                | "COM1"
                | "COM2"
                | "COM3"
                | "COM4"
                | "COM5"
                | "COM6"
                | "COM7"
                | "COM8"
                | "COM9"
                | "LPT1"
                | "LPT2"
                | "LPT3"
                | "LPT4"
                | "LPT5"
                | "LPT6"
                | "LPT7"
                | "LPT8"
                | "LPT9"
        )
}

pub fn available(root: &Path) -> Result<Vec<Plugin>> {
    let manifest: BuildManifest = read_json(&root.join("plugins/build-manifest.json"))?;
    let mut ids = BTreeSet::new();
    for plugin in &manifest.plugins {
        ensure!(
            segment(&plugin.id) && segment(&plugin.binary),
            "构建清单有无效插件 ID 或目标文件名：{}",
            plugin.id
        );
        ensure!(
            match (&plugin.package, &plugin.go_module) {
                (Some(package), None) => segment(package),
                (None, Some(module)) => segment(module),
                _ => false,
            },
            "插件 {} 必须且只能声明一个有效的 Cargo 包名或 Go 模块目录名",
            plugin.id
        );
        let id = plugin.id.to_ascii_lowercase();
        ensure!(
            !matches!(id.as_str(), "gsm-agent" | "gsm-dev-client" | "gsm-panel") && ids.insert(id),
            "构建清单有重复或冲突的组件 ID：{}",
            plugin.id
        );
    }
    let configured = manifest.plugins.len();
    let available: Vec<_> = manifest
        .plugins
        .into_iter()
        .filter(|plugin| {
            if let Some(reason) = plugin.target_issue(OS, ARCH) {
                println!("  不编译 {} {}：{reason}", plugin.id, plugin.version);
                false
            } else {
                true
            }
        })
        .collect();
    if configured > 0 && available.is_empty() {
        println!("当前平台 {OS}/{ARCH} 没有可编译插件。");
    }
    Ok(available)
}

pub fn executable(name: &str) -> String {
    format!("{name}{EXE_SUFFIX}")
}

fn launcher_package_env(key: &str) -> bool {
    key == "OUT_DIR" || key.starts_with("CARGO_MANIFEST_") || key.starts_with("CARGO_PKG_")
}

fn cargo(root: &Path) -> Command {
    let mut command = Command::new(std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into()));
    command.current_dir(root).env_remove(SIGNING_KEY_ENV);
    // cargo run 注入的是启动器的包元数据，不是子构建的输入；否则 ring 等构建脚本会反复失效。
    for (key, _) in std::env::vars_os() {
        if key.to_str().is_some_and(launcher_package_env) {
            command.env_remove(key);
        }
    }
    command
}

fn cargo_build(
    root: &Path,
    target_triple: &str,
    packages: &[&str],
    public: Option<&ReleasePublicKey>,
) -> Result<()> {
    let mut command = cargo(root);
    if let Some(public) = public {
        command.env(PUBLIC_KEY_ENV, public_hex(public));
    }
    command.args(["build", "--locked", "--release", "--target", target_triple]);
    for package in packages {
        command.arg("--package").arg(package);
    }
    let status = command.status().context("无法执行 Cargo 构建")?;
    ensure!(status.success(), "Cargo 构建失败（{status}）；未应用更新");
    Ok(())
}

const HOST_TARGET: &str = env!("GSM_DEV_TARGET");

fn require_single_bundle_digest(digest: &str) -> Result<()> {
    ensure!(
        gsm_release_package::maintenance::configured_file_digests(digest)
            .is_ok_and(|values| values.len() == 1),
        "请将 GSM_TRUSTED_FILE_BUNDLE_SHA256 设为本次已签名文件组合包的单个 64 位小写十六进制摘要后重试"
    );
    Ok(())
}

pub fn build_trusted_linux_setup(root: &Path, output: &Path) -> Result<PathBuf> {
    let public = configured_public_key()?;
    require_single_bundle_digest(
        &std::env::var("GSM_TRUSTED_FILE_BUNDLE_SHA256").unwrap_or_default(),
    )?;
    let workspace = crate::session::Workspace::open(root)?;
    fs::create_dir_all(output).context("无法创建 Linux 安装入口输出目录")?;
    build_linux_setup(
        &workspace.root,
        &workspace.home,
        output,
        Some(&public),
        "x86_64-unknown-linux-gnu",
    )
    .context("构建 Linux x86_64 安装入口失败，请核对构建环境并使用新输出目录重试")
}

#[cfg(target_os = "linux")]
pub fn build_file_executor_manager(
    root: &Path,
    home: &Path,
    output: &Path,
    public: Option<&ReleasePublicKey>,
) -> Result<PathBuf> {
    build_linux_setup(root, home, output, public, HOST_TARGET)
}

fn build_linux_setup(
    root: &Path,
    home: &Path,
    output: &Path,
    public: Option<&ReleasePublicKey>,
    target: &str,
) -> Result<PathBuf> {
    let _lock = crate::session::exclusive(&home.join("build.lock"))?;
    let metadata = cargo_metadata(root)?;
    cargo_build(root, target, &["gsm-setup"], public)?;
    crate::setup_entry::write_linux(&metadata.release_dir(target).join("gsm-setup"), output)
}

#[derive(Deserialize)]
struct Metadata {
    target_directory: PathBuf,
    packages: Vec<PackageVersion>,
}
#[derive(Deserialize)]
struct PackageVersion {
    name: String,
    version: String,
}

impl Metadata {
    fn version(&self, name: &str) -> Result<String> {
        self.packages
            .iter()
            .find(|p| p.name == name)
            .map(|p| p.version.clone())
            .with_context(|| format!("Cargo 清单缺少组件 {name}"))
    }

    fn release_dir(&self, target: &str) -> PathBuf {
        self.target_directory.join(target).join("release")
    }
}

fn cargo_metadata(root: &Path) -> Result<Metadata> {
    let output = cargo(root)
        .args(["metadata", "--locked", "--no-deps", "--format-version", "1"])
        .output()
        .context("无法读取 Cargo 工作区信息")?;
    ensure!(
        output.status.success(),
        "读取 Cargo 工作区信息失败：{}",
        String::from_utf8_lossy(&output.stderr).trim()
    );
    serde_json::from_slice(&output.stdout).context("无法解析 Cargo 工作区信息")
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Binary {
    pub path: PathBuf,
    pub version: String,
    pub sha256: String,
}

impl Binary {
    pub fn missing(&self) -> Result<bool> {
        match fs::metadata(&self.path) {
            Ok(metadata) => {
                ensure!(metadata.is_file(), "载荷不是文件：{}", self.path.display());
                Ok(false)
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(true),
            Err(error) => {
                Err(error).with_context(|| format!("无法检查载荷 {}", self.path.display()))
            }
        }
    }
}

// 菜单 1 仅构建需要的开发程序，不构建安装器，不产生发行包。
pub fn current_client(
    root: &Path,
    home: &Path,
    selected: &Binary,
    public: &ReleasePublicKey,
) -> Result<Binary> {
    current_binary(
        root,
        home,
        "gsm-dev-client",
        "clients",
        Some(selected),
        public,
    )
}

pub fn rebuild_agent(root: &Path, home: &Path, public: &ReleasePublicKey) -> Result<Binary> {
    current_binary(root, home, "gsm-agent", "agents", None, public)
}

fn current_binary(
    root: &Path,
    home: &Path,
    id: &str,
    cache: &str,
    selected: Option<&Binary>,
    public: &ReleasePublicKey,
) -> Result<Binary> {
    let _lock = crate::session::exclusive(&home.join("build.lock"))?;
    let metadata = cargo_metadata(root)?;
    cargo_build(root, HOST_TARGET, &[id], Some(public))?;
    let name = executable(id);
    let source = metadata.release_dir(HOST_TARGET).join(&name);
    let sha256 = digest(&source)?;
    if let Some(selected) = selected
        && selected.sha256 == sha256
        && !selected.missing()?
    {
        ensure!(
            digest(&selected.path)? == sha256,
            "调试客户端载荷摘要不符：{}",
            selected.path.display()
        );
        return Ok(selected.clone());
    }
    let version = metadata.version(id)?;
    let path = snapshot_binary(&home.join(cache), &source, &name, &sha256)?;
    Ok(Binary {
        path,
        version,
        sha256,
    })
}

fn snapshot_binary(cache: &Path, source: &Path, name: &str, sha256: &str) -> Result<PathBuf> {
    let dir = cache.join(sha256);
    fs::create_dir_all(&dir)?;
    let dest = dir.join(name);
    if !dest.try_exists()? {
        // 即使摘要目录还在也能补回缺失的文件；先校验副本，再原子发布，且不覆盖现有文件。
        let tmp = tempfile::NamedTempFile::new_in(&dir)?;
        fs::copy(source, tmp.path())?;
        ensure!(digest(tmp.path())? == sha256, "暂存 {name} 时载荷发生变化");
        tmp.persist_noclobber(&dest)
            .context("无法发布开发程序副本")?;
    }
    ensure!(
        digest(&dest)? == sha256,
        "开发程序缓存摘要不符：{}",
        dest.display()
    );
    Ok(dest)
}

fn copy(stage: &Path, source: &Path, rel: &str) -> Result<Payload> {
    let dest = stage.join(rel);
    fs::create_dir_all(dest.parent().context("组件缺少目录")?)?;
    fs::copy(source, &dest).with_context(|| format!("无法收集构建产物 {}", source.display()))?;
    payload(stage, rel)
}

fn payload(stage: &Path, rel: &str) -> Result<Payload> {
    Ok(Payload {
        path: rel.to_owned(),
        sha256: digest(&stage.join(rel))?,
    })
}

fn bundle(stage: &Path, output: &Path, paths: &[&str], os: &str) -> Result<()> {
    let file = File::create(output)?;
    if os == "windows" {
        let mut zip = zip::ZipWriter::new(file);
        let options = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated)
            .last_modified_time(zip::DateTime::default());
        for path in paths {
            zip.start_file(*path, options)?;
            io::copy(&mut File::open(stage.join(path))?, &mut zip)?;
        }
        zip.finish()?.sync_all()?;
    } else if os == "linux" {
        let mut tar = tar::Builder::new(GzEncoder::new(file, Compression::fast()));
        tar.mode(tar::HeaderMode::Deterministic);
        for path in paths {
            tar.append_path_with_name(stage.join(path), path)?;
        }
        tar.into_inner()?.finish()?.sync_all()?;
    } else {
        bail!("不支持目标系统：{os}");
    }
    Ok(())
}

fn configured_public_key() -> Result<ReleasePublicKey> {
    let text = std::env::var(PUBLIC_KEY_ENV)
        .context("需要构建输入 GSM_RELEASE_PUBLIC_KEY_HEX（仅 32 字节原始公钥）")?;
    parse_public_key(&text)
}

fn public_hex(public: &ReleasePublicKey) -> String {
    public.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn read_signing_key(path: &Path) -> Result<Vec<u8>> {
    // 路径和私钥内容不进入日志、制品或子进程参数。
    ensure!(!path.as_os_str().is_empty(), "未提供发行签名私钥文件");
    let meta = fs::symlink_metadata(path).context("无法读取发行签名私钥文件")?;
    ensure!(meta.is_file(), "发行签名私钥须是非链接普通文件");
    let file = File::open(path).context("无法打开发行签名私钥文件")?;
    let mut key = Vec::new();
    file.take(MAX_SIGNING_KEY_BYTES + 1)
        .read_to_end(&mut key)
        .context("无法读取发行签名私钥内容")?;
    ensure!(
        !key.is_empty() && key.len() as u64 <= MAX_SIGNING_KEY_BYTES,
        "发行签名私钥为空或超过大小上限"
    );
    Ok(key)
}

fn owner_key(required: bool, public: &ReleasePublicKey) -> Result<Option<Vec<u8>>> {
    let key = std::env::var_os(SIGNING_KEY_ENV);
    explicit_owner_key(key.as_deref().map(Path::new), required, public)
}

fn explicit_owner_key(
    path: Option<&Path>,
    required: bool,
    public: &ReleasePublicKey,
) -> Result<Option<Vec<u8>>> {
    let key = path.map(read_signing_key).transpose()?;
    ensure!(
        !required || key.is_some(),
        "正式签名要求 GSM_RELEASE_SIGNING_KEY 指向本机所有者 PKCS#8 DER 文件"
    );
    if let Some(bytes) = &key {
        ensure!(
            release_public_key_from_pkcs8(bytes)? == *public,
            "签名私钥与 GSM_RELEASE_PUBLIC_KEY_HEX 的所有者不匹配"
        );
    }
    Ok(key)
}

pub fn offline_sign(input: &Path, output: &Path, expected_sha: &str) -> Result<String> {
    let key = owner_key(true, &configured_public_key()?)?.context("缺少本机发行私钥")?;
    sign_archive(input, output, expected_sha, &key)
}

fn bundle_release(
    stage: &Path,
    archive: &Path,
    manifest: &ReleaseManifest<'_>,
    public: &ReleasePublicKey,
    key: Option<&[u8]>,
) -> Result<String> {
    let mut bytes = serde_json::to_vec_pretty(manifest)?;
    bytes.push(b'\n');
    fs::write(stage.join(RELEASE_MANIFEST_PATH), &bytes)?;
    let mut paths: Vec<_> = manifest
        .files
        .iter()
        .chain(manifest.components.iter().flat_map(|c| &c.files))
        .map(|payload| payload.path.as_str())
        .collect();
    paths.push(RELEASE_MANIFEST_PATH);
    if let Some(key) = key {
        let signature = sign_release_manifest(&bytes, key)?;
        fs::write(stage.join(RELEASE_SIGNATURE_PATH), signature)?;
        paths.push(RELEASE_SIGNATURE_PATH);
    }
    paths.sort_unstable();
    bundle(stage, archive, &paths, manifest.os)?;
    // 必须用编译时传入的公开信任根重开最终归档，不能重新从待签私钥推导信任根。
    let package = if key.is_some() {
        let (package, signature) =
            Package::open_classified_for(archive, manifest.os, manifest.arch, public)
                .context("生成的归档无法通过发行签名校验")?;
        signature.require(false, false)?;
        package
    } else {
        Package::open_pinned_for(archive, manifest.os, manifest.arch)?
    };
    package.verify_payloads()?;
    for component in package
        .manifest()
        .components
        .iter()
        .filter(|c| c.kind == "plugin")
    {
        package.plugin_manifest(&component.id)?;
    }
    Ok(package.fingerprint().into())
}

pub fn build_development(
    root: &Path,
    home: &Path,
    selected: &Selection,
    panel: Option<&Path>,
    identity: &Development,
) -> Result<Release> {
    build_selected(
        root,
        home,
        home,
        selected,
        panel,
        &identity.public,
        Some(&identity.key),
    )
}

pub fn build_publication(
    root: &Path,
    home: &Path,
    output: &Path,
    selected: &Selection,
    panel: Option<&Path>,
    require_signature: bool,
) -> Result<Release> {
    let public = configured_public_key()?;
    let signing_key = owner_key(require_signature, &public)?;
    build_selected(
        root,
        home,
        output,
        selected,
        panel,
        &public,
        signing_key.as_deref(),
    )
}

fn build_selected(
    root: &Path,
    home: &Path,
    output: &Path,
    selected: &Selection,
    panel: Option<&Path>,
    public: &ReleasePublicKey,
    signing_key: Option<&[u8]>,
) -> Result<Release> {
    for plugin in &selected.plugins {
        if let Some(reason) = plugin.target_issue(OS, ARCH) {
            bail!("不能编译 {}：{reason}", plugin.id);
        }
        plugin
            .manifest(OS, ARCH)
            .validate_metadata()
            .with_context(|| format!("插件 {} 的构建元数据无效", plugin.id))?;
    }
    let mut go_builds = Vec::new();
    for plugin in &selected.plugins {
        if let Some(module) = &plugin.go_module {
            let build = go::Build::check(&root.join("plugins").join(module), OS, ARCH)
                .with_context(|| format!("无法准备 Go 插件 {}", plugin.id))?;
            go_builds.push((plugin, build));
        }
    }
    let _lock = crate::session::exclusive(&home.join("build.lock"))?;
    let metadata = cargo_metadata(root)?;
    let mut packages: Vec<&str> = selected
        .plugins
        .iter()
        .filter_map(|p| p.package.as_deref())
        .collect();
    if selected.agent {
        packages.push("gsm-agent");
    }
    ensure!(
        !packages.is_empty() || !go_builds.is_empty() || selected.client || panel.is_some(),
        "没有选择构建组件"
    );
    // 安装入口在压缩包外；插件单包与仅框架包也必须能直接交付给用户。
    packages.push("gsm-setup");
    cargo_build(root, HOST_TARGET, &packages, Some(public))?;
    if selected.client {
        cargo_build(root, HOST_TARGET, &["gsm-dev-client"], Some(public))?;
    }
    let host = metadata.release_dir(HOST_TARGET);
    let releases = output.join("releases");
    fs::create_dir_all(&releases)?;
    let candidate = tempfile::Builder::new()
        .prefix(".pending-")
        .tempdir_in(&releases)?;
    let stage = candidate.path().join("payload");
    fs::create_dir(&stage)?;
    let mut components = Vec::new();
    let mut files = Vec::new();
    for (enabled, id, kind) in [
        (selected.agent, "gsm-agent", "agent"),
        (selected.client, "gsm-dev-client", "devClient"),
    ] {
        if !enabled {
            continue;
        }
        let name = executable(id);
        let path = format!("bin/{name}");
        let file = copy(&stage, &host.join(name), &path)?;
        components.push(Component {
            id: id.to_owned(),
            kind: kind.to_owned(),
            version: metadata.version(id)?,
            path: path.clone(),
            package_digest: None,
            panel_schema: None,
            plugin_manifest: None,
            default_selected: None,
            dependencies: vec![],
            files: vec![file],
        });
        if id == "gsm-agent" {
            let output = Command::new(stage.join(&path))
                .env_remove(SIGNING_KEY_ENV)
                .arg("release-info")
                .output()
                .context("无法核对打包 Agent 的标准部署协议")?;
            let info: serde_json::Value =
                serde_json::from_slice(&output.stdout).context("Agent 构建元数据无效")?;
            ensure!(
                output.status.success()
                    && info["standardDeploymentProtocol"]
                        == gsm_release_package::policy::STANDARD_DEPLOYMENT_PROTOCOL,
                "Agent 构建未报告兼容的标准部署协议，未发布归档"
            );
            let descriptor = "docs/agent-descriptor.bin";
            fs::create_dir_all(stage.join("docs"))?;
            let status = Command::new(stage.join(&path))
                .env_remove(SIGNING_KEY_ENV)
                .arg("descriptor")
                .arg(stage.join(descriptor))
                .status()
                .context("无法导出 Agent 的协议描述符")?;
            ensure!(status.success(), "导出协议描述符失败（{status}）");
            files.push(payload(&stage, descriptor)?);
        } else if id == "gsm-dev-client" {
            fs::create_dir_all(stage.join("docs"))?;
            for (name, license) in [
                (
                    "docs/xterm-license.txt",
                    include_str!("../../dev-client/web/vendor/xterm/LICENSE"),
                ),
                (
                    "docs/xterm-fit-license.txt",
                    include_str!("../../dev-client/web/vendor/xterm-fit/LICENSE"),
                ),
            ] {
                fs::write(stage.join(name), license)?;
                files.push(payload(&stage, name)?);
            }
        }
    }
    for plugin in selected.plugins.iter().filter(|p| p.package.is_some()) {
        components.push(collect_plugin(&stage, &host, plugin)?);
    }
    if OS == "linux" && selected.plugins.iter().any(|p| p.id == "file.manager") {
        let triple = "x86_64-unknown-linux-musl";
        cargo_build(root, triple, &["gsm-file-access"], Some(public))
            .context("无法构建静态 Linux 文件执行器；请检查 musl 工具链")?;
        let path = "bin/gsm-file-executor";
        let source = metadata.release_dir(triple).join("gsm-file-executor");
        components.push(Component {
            id: "gsm-file-executor".into(),
            kind: "fileExecutor".into(),
            version: metadata.version("gsm-file-access")?,
            path: path.into(),
            package_digest: None,
            panel_schema: None,
            plugin_manifest: None,
            default_selected: None,
            dependencies: vec![],
            files: vec![copy(&stage, &source, path)?],
        });
    }
    if !go_builds.is_empty() {
        let go_host = tempfile::tempdir_in(candidate.path())?;
        fs::create_dir_all(stage.join("docs"))?;
        for (plugin, build) in go_builds {
            let binary = go_host.path().join(executable(&plugin.binary));
            let path = format!("docs/{}-go-notices.txt", plugin.id);
            build
                .compile(&binary, &stage.join(&path))
                .with_context(|| format!("Go 插件 {} 构建失败；未应用更新", plugin.id))?;
            components.push(collect_plugin(&stage, go_host.path(), plugin)?);
            files.push(payload(&stage, &path)?);
        }
    }
    if let Some(panel_root) = panel {
        let built = build_panel(panel_root, home, public)?;
        let path = format!("bin/{}", executable("gsm-panel"));
        let file = copy(&stage, &built.binary.path, &path)?;
        ensure!(file.sha256 == built.binary.sha256, "面板缓存摘要发生变化");
        components.push(Component {
            id: "gsm-panel".into(),
            kind: "panel".into(),
            version: built.binary.version,
            path,
            package_digest: None,
            panel_schema: Some(built.schema),
            plugin_manifest: None,
            default_selected: None,
            dependencies: vec![],
            files: vec![file],
        });
    }
    fs::write(stage.join("README.md"), PACKAGE_README)?;
    files.push(payload(&stage, "README.md")?);
    let manifest = ReleaseManifest {
        format_version: format_version(&components),
        os: OS,
        arch: ARCH,
        components: &components,
        files,
    };
    let archive_name = format!(
        "{}-{OS}-{ARCH}.{}",
        if panel.is_some() {
            "gsmanager"
        } else {
            "gsm-agent"
        },
        if OS == "windows" { "zip" } else { "tar.gz" }
    );
    let archive_sha256 = bundle_release(
        &stage,
        &candidate.path().join(&archive_name),
        &manifest,
        public,
        signing_key,
    )
    .context("离线压缩包生成失败；未应用更新")?;
    let entry = crate::setup_entry::publish(&host.join(executable("gsm-setup")), candidate.path())?;
    let entry_name = entry.file_name().context("安装入口缺少名称")?.to_owned();
    let path = store::publish(candidate, &releases, &archive_name, &entry_name)?;
    Ok(Release {
        stage: path.join("payload"),
        archive: path.join(archive_name),
        archive_sha256,
        setup_entry: path.join(entry_name),
        components,
    })
}

fn format_version(components: &[Component]) -> u32 {
    if components.iter().any(|c| c.kind == "panel") {
        3
    } else if components
        .iter()
        .any(|c| c.default_selected.is_some() || c.kind == "fileExecutor")
    {
        2
    } else {
        1
    }
}

fn collect_plugin(stage: &Path, host: &Path, plugin: &Plugin) -> Result<Component> {
    let manifest = plugin.manifest(OS, ARCH);
    let path = format!("plugins/{}", plugin.id);
    let file = copy(
        stage,
        &host.join(&manifest.entry),
        &format!("{path}/{}", manifest.entry),
    )?;
    let manifest_path = format!("{path}/plugin.json");
    write_json(&stage.join(&manifest_path), &manifest)?;
    let package_digest = Some(gsm_release_package::plugin_digest(&manifest, &file.sha256)?);
    Ok(Component {
        id: plugin.id.clone(),
        kind: "plugin".into(),
        version: plugin.version.clone(),
        path,
        package_digest,
        panel_schema: None,
        dependencies: vec![Dependency {
            id: "gsm-agent".into(),
            ipc_major: Some(manifest.ipc_major),
        }],
        plugin_manifest: Some(manifest),
        default_selected: (!plugin.default_selected()).then_some(false),
        files: vec![file, payload(stage, &manifest_path)?],
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn setup_only_requires_one_canonical_signed_bundle_digest() -> Result<()> {
        let digest = "ab".repeat(32);
        require_single_bundle_digest(&digest)?;
        assert!(require_single_bundle_digest("").is_err());
        assert!(require_single_bundle_digest(&digest.to_uppercase()).is_err());
        assert!(require_single_bundle_digest(&format!("{digest},{}", "cd".repeat(32))).is_err());
        Ok(())
    }

    #[test]
    fn nested_cargo_drops_package_metadata_but_preserves_build_configuration() {
        for key in [
            "CARGO_MANIFEST_DIR",
            "CARGO_MANIFEST_PATH",
            "CARGO_PKG_NAME",
            "CARGO_PKG_VERSION_PATCH",
            "OUT_DIR",
        ] {
            assert!(launcher_package_env(key));
        }
        for key in [
            "CARGO_TARGET_DIR",
            "CARGO_BUILD_BUILD_DIR",
            "CARGO_INCREMENTAL",
            "CARGO_HOME",
        ] {
            assert!(!launcher_package_env(key));
        }
        let command = cargo(Path::new("."));
        for (key, _) in std::env::vars().filter(|(key, _)| launcher_package_env(key)) {
            assert!(
                command
                    .get_envs()
                    .any(|(name, value)| name == key.as_str() && value.is_none())
            );
        }
    }

    #[test]
    fn archives_ignore_source_mtime_and_keep_executable_mode() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let payload = root.join("program");
        fs::write(&payload, b"binary")?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&payload, fs::Permissions::from_mode(0o755))?;
        }
        for os in ["linux", "windows"] {
            let before = root.join("before");
            let after = root.join("after");
            let file = File::options().write(true).open(&payload)?;
            file.set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(1))?;
            bundle(root, &before, &["program"], os)?;
            file.set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(3600))?;
            bundle(root, &after, &["program"], os)?;
            assert_eq!(fs::read(&before)?, fs::read(&after)?);
            #[cfg(unix)]
            if os == "linux" {
                let stream = flate2::read::GzDecoder::new(File::open(&after)?);
                let mut tar = tar::Archive::new(stream);
                assert_eq!(
                    tar.entries()?.next().unwrap()?.header().mode()? & 0o111,
                    0o111
                );
            }
        }
        Ok(())
    }

    #[test]
    fn plugin_packaging_round_trips_verified_metadata() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let host = temp.path().join("host");
        let stage = temp.path().join("payload");
        fs::create_dir(&host)?;
        fs::create_dir(&stage)?;
        let config: BuildManifest =
            serde_json::from_str(include_str!("../../../plugins/build-manifest.json"))?;
        let mut components = Vec::new();
        for plugin in config.plugins {
            for os in ["windows", "linux"] {
                for arch in ["x86_64", "aarch64"] {
                    assert_eq!(
                        plugin.target_issue(os, arch).is_none(),
                        match plugin.id.as_str() {
                            "terminal.pty"
                            | "process.native"
                            | "network.egress"
                            | "file.manager"
                            | "steam.deployment"
                            | "node.monitor"
                            | "java.runtime"
                            | "minecraft.deployment" => arch == "x86_64",
                            "process.docker" => os == "linux" && arch == "x86_64",
                            _ => true,
                        },
                        "{} on {os}/{arch}",
                        plugin.id,
                    );
                }
            }
            match plugin.id.as_str() {
                "network.egress" | "file.manager" => assert!(plugin.default_selected()),
                "demo.echo" | "demo.identity" => assert!(!plugin.default_selected()),
                _ => (),
            }
            if plugin.id == "steam.deployment" {
                for os in ["linux", "windows"] {
                    let json = serde_json::to_vec(&plugin.manifest(os, "x86_64"))?;
                    let manifest: Manifest = serde_json::from_slice(&json)?;
                    manifest.validate_metadata()?;
                    let mut expected = vec![PluginDependency {
                        id: "process.native".into(),
                        version_requirement: Some(">=0.3.3".into()),
                    }];
                    if os == "linux" {
                        expected.push(PluginDependency {
                            id: "process.docker".into(),
                            version_requirement: Some(">=0.2.13".into()),
                        });
                    }
                    assert_eq!(manifest.dependencies, expected);
                }
            }
            if plugin.id == "java.runtime" {
                assert!(!plugin.default_selected());
                assert_eq!(plugin.dependencies[0].id, "network.egress");
                assert_eq!(plugin.probe.as_ref().unwrap().action, "java.list");
            }
            if plugin.id == "node.monitor" {
                let probe = plugin.probe.as_ref().context("节点监控缺少开发启用探针")?;
                assert_eq!(probe.action, "node.resources.get");
                assert_eq!(probe.input, serde_json::json!({}));
            }
            if plugin.id == "process.native" {
                let probe = plugin.probe.as_ref().context("原生进程缺少开发启用探针")?;
                assert_eq!(probe.action, "instance.list");
                assert_eq!(probe.input, serde_json::json!({}));
            }
            assert!(
                plugin
                    .target_issue("macos", "aarch64")
                    .unwrap()
                    .contains("macos/aarch64")
            );
            if plugin.target_issue(OS, ARCH).is_some() {
                continue;
            }
            fs::write(host.join(executable(&plugin.binary)), b"not a real Worker")?;
            components.push(collect_plugin(&stage, &host, &plugin)?);
        }
        let old_components: Vec<_> = components
            .iter()
            .filter(|c| {
                !matches!(
                    c.id.as_str(),
                    "network.egress"
                        | "file.manager"
                        | "steam.deployment"
                        | "java.runtime"
                        | "minecraft.deployment"
                )
            })
            .cloned()
            .map(|mut component| {
                // 旧格式没有显式默认选择字段。
                component.default_selected = None;
                component
            })
            .collect();
        assert_eq!(format_version(&old_components), 1);
        assert!(
            serde_json::to_value(&old_components)?
                .as_array()
                .unwrap()
                .iter()
                .all(|c| c.get("defaultSelected").is_none())
        );
        if OS == "linux" && ARCH == "x86_64" {
            let entry = "bin/gsm-file-executor";
            let source = host.join("gsm-file-executor");
            fs::write(&source, b"not a real executor")?;
            components.push(Component {
                id: "gsm-file-executor".into(),
                kind: "fileExecutor".into(),
                version: "0.1.0".into(),
                path: entry.into(),
                package_digest: None,
                panel_schema: None,
                plugin_manifest: None,
                default_selected: None,
                dependencies: vec![],
                files: vec![copy(&stage, &source, entry)?],
            });
        }
        let root_manifest = "release-manifest.json";
        write_json(
            &stage.join(root_manifest),
            &ReleaseManifest {
                format_version: format_version(&components),
                os: OS,
                arch: ARCH,
                components: &components,
                files: vec![],
            },
        )?;
        let mut names = components
            .iter()
            .flat_map(|c| c.files.iter().map(|p| p.path.as_str()))
            .collect::<Vec<_>>();
        names.push(root_manifest);
        let path = temp.path().join("demo.bundle");
        bundle(&stage, &path, &names, OS)?;
        let package = gsm_release_package::Package::open(&path)?;
        for id in ["demo.echo", "demo.identity"] {
            let manifest = package.plugin_manifest(id)?;
            assert!(manifest.description.is_some());
            assert_eq!(manifest.default_enabled, Some(false));
            assert_eq!(manifest.supported_targets.len(), 4);
        }
        if ARCH == "x86_64" {
            let monitor = package.plugin_manifest("node.monitor")?;
            assert_eq!(monitor.entry, executable("gsm-plugin-node-monitor"));
            assert_eq!(monitor.default_enabled, Some(true));
            assert!(monitor.compatibility(OS, ARCH, "0.7.0", 1).is_err());
            monitor.compatibility(OS, ARCH, "0.8.0", 1)?;
            let terminal = package.plugin_manifest("terminal.pty")?;
            assert_eq!(terminal.supported_targets.len(), 2);
            assert_eq!(terminal.default_enabled, Some(true));
            assert!(terminal.compatibility(OS, ARCH, "0.3.0", 1).is_err());
            terminal.compatibility(OS, ARCH, "0.4.0", 1)?;
            let native = package.plugin_manifest("process.native")?;
            assert_eq!(native.supported_targets.len(), 2);
            assert_eq!(native.default_enabled, Some(true));
            assert_eq!(native.agent_version_requirement.as_deref(), Some(">=0.8.0"));
            assert!(native.compatibility(OS, ARCH, "0.7.0", 1).is_err());
            native.compatibility(OS, ARCH, "0.8.0", 1)?;
            if OS == "linux" {
                let docker = package.plugin_manifest("process.docker")?;
                assert_eq!(docker.default_enabled, Some(true));
                assert!(docker.compatibility(OS, ARCH, "0.7.0", 1).is_err());
                docker.compatibility(OS, ARCH, "0.8.0", 1)?;
            }
            let egress = package.plugin_manifest("network.egress")?;
            assert_eq!(package.manifest().format_version, 2);
            let packaged_egress = package
                .manifest()
                .components
                .iter()
                .find(|c| c.id == "network.egress")
                .unwrap();
            assert!(packaged_egress.default_selected());
            assert_eq!(egress.entry, executable("gsm-network-egress"));
            let source = components
                .iter()
                .find(|c| c.id == "network.egress")
                .unwrap();
            assert_eq!(egress.version, source.version);
            assert_eq!(egress.default_enabled, Some(true));
            assert!(egress.compatibility(OS, ARCH, "0.5.0", 1).is_err());
            egress.compatibility(OS, ARCH, "0.6.0", 1)?;
            let files = package.plugin_manifest("file.manager")?;
            assert_eq!(files.entry, executable("gsm-plugin-file-manager"));
            assert_eq!(files.default_enabled, Some(OS == "windows"));
            assert!(files.compatibility(OS, ARCH, "0.6.0", 1).is_err());
            files.compatibility(OS, ARCH, "0.7.0", 1)?;
            let steam = package.plugin_manifest("steam.deployment")?;
            assert!(
                package
                    .manifest()
                    .components
                    .iter()
                    .any(|c| c.id == "steam.deployment" && !c.default_selected())
            );
            assert_eq!(steam.entry, executable("gsm-plugin-steam-deployment"));
            assert_eq!(steam.default_enabled, Some(true));
            assert!(steam.compatibility(OS, ARCH, "0.7.0", 1).is_err());
            steam.compatibility(OS, ARCH, "0.8.0", 1)?;
            assert_eq!(steam.dependencies.len(), if OS == "linux" { 2 } else { 1 });
            let component = package
                .manifest()
                .components
                .iter()
                .find(|c| c.id == "steam.deployment")
                .unwrap();
            assert_eq!(component.dependencies.len(), 1);
            assert_eq!(component.dependencies[0].id, "gsm-agent");
            assert_eq!(component.dependencies[0].ipc_major, Some(steam.ipc_major));
            if OS == "linux" {
                assert_eq!(steam.dependencies[1].id, "process.docker");
                assert_eq!(
                    steam.dependencies[1].version_requirement.as_deref(),
                    Some(">=0.2.13")
                );
            }
            assert_eq!(steam.dependencies[0].id, "process.native");
            let requirement = steam.dependencies[0]
                .version_requirement
                .as_deref()
                .unwrap();
            assert!(gsm_plugin_manifest::dependency_version_matches(
                requirement,
                &native.version
            ));
            assert!(!gsm_plugin_manifest::dependency_version_matches(
                requirement,
                "0.3.2"
            ));
        }
        Ok(())
    }

    #[test]
    fn checks_path_segments_and_digests() -> Result<()> {
        let temp = tempfile::tempdir()?;
        for value in ["../x", "a/b", "a\\b", "c:x", ".", "..", "x.", "CON.exe"] {
            assert!(!segment(value), "{value}");
        }
        for value in ["demo.echo", "gsm-plugin-1", "example_1"] {
            assert!(segment(value));
        }
        let file = temp.path().join("x");
        fs::write(&file, b"abc")?;
        assert_eq!(
            digest(&file)?,
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        Ok(())
    }

    #[test]
    fn client_snapshots_reuse_identical_web_builds_and_preserve_old_ones() -> Result<()> {
        let root = tempfile::tempdir()?;
        let cache = root.path().join("clients");
        let source = root.path().join("build");
        fs::write(&source, b"old page")?;
        let name = executable("gsm-dev-client");
        let old = snapshot_binary(&cache, &source, &name, &digest(&source)?)?;
        fs::write(&source, b"new page, same version")?;
        let hash = digest(&source)?;
        let latest = snapshot_binary(&cache, &source, &name, &hash)?;
        assert_ne!(latest, old);
        assert_eq!(fs::read(old)?, b"old page");
        assert_eq!(snapshot_binary(&cache, &source, &name, &hash)?, latest);
        assert_eq!(fs::read_dir(&cache)?.count(), 2);
        fs::remove_file(&latest)?;
        assert!(latest.parent().unwrap().is_dir());
        assert_eq!(snapshot_binary(&cache, &source, &name, &hash)?, latest);
        assert_eq!(digest(&latest)?, hash);
        fs::write(&latest, b"damaged snapshot")?;
        assert!(snapshot_binary(&cache, &source, &name, &hash).is_err());
        assert_eq!(fs::read(&latest)?, b"damaged snapshot");
        Ok(())
    }

    #[test]
    fn release_builder_writes_verifiable_root_signature_only_when_configured() -> Result<()> {
        // RFC 8032 公共测试向量，仅供测试；绝不能作为发布私钥或节点信任配置。
        let seed = "9d61b19deffd5a60ba844af492ec2cc44449c5697b326919703bac031cae7f60";
        let mut pkcs8 = vec![
            0x30, 0x2e, 0x02, 0x01, 0x00, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x04, 0x22,
            0x04, 0x20,
        ];
        for pair in seed.as_bytes().chunks_exact(2) {
            pkcs8.push(u8::from_str_radix(std::str::from_utf8(pair)?, 16)?);
        }
        let public = release_public_key_from_pkcs8(&pkcs8)?;
        assert_eq!(
            public_hex(&public),
            "d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a"
        );
        let temp = tempfile::tempdir()?;
        let other = release_public_key_from_pkcs8(&crate::signing::generate()?)?;
        let key_path = temp.path().join("explicit-publication-test.pk8");
        fs::write(&key_path, &pkcs8)?;
        assert!(explicit_owner_key(None, false, &public)?.is_none());
        assert!(explicit_owner_key(None, true, &public).is_err());
        assert!(explicit_owner_key(Some(&key_path), true, &public)?.is_some());
        assert!(explicit_owner_key(Some(&key_path), false, &other).is_err());
        for (os, name) in [("windows", "bin/gsm-agent.exe"), ("linux", "bin/gsm-agent")] {
            let stage = temp.path().join(os);
            fs::create_dir_all(stage.join("bin"))?;
            fs::write(stage.join(name), b"test Agent payload")?;
            let components = [Component {
                id: "gsm-agent".into(),
                kind: "agent".into(),
                version: "0.1.0".into(),
                path: name.into(),
                package_digest: None,
                panel_schema: None,
                plugin_manifest: None,
                default_selected: None,
                dependencies: vec![],
                files: vec![payload(&stage, name)?],
            }];
            let manifest = ReleaseManifest {
                format_version: format_version(&components),
                os,
                arch: ARCH,
                components: &components,
                files: vec![],
            };
            let unsigned = temp.path().join(format!("{os}-unsigned"));
            let unsigned_sha = bundle_release(&stage, &unsigned, &manifest, &public, None)?;
            let before = fs::read(stage.join(RELEASE_MANIFEST_PATH))?;
            assert!(!stage.join(RELEASE_SIGNATURE_PATH).exists());
            Package::open_for(&unsigned, os, ARCH)?;
            assert!(Package::open_verified(&unsigned, &[public]).is_err());

            let signed = temp.path().join(format!("{os}-signed"));
            assert!(bundle_release(&stage, &signed, &manifest, &other, Some(&pkcs8)).is_err());
            bundle_release(&stage, &signed, &manifest, &public, Some(&pkcs8))?;
            assert_eq!(fs::read(stage.join(RELEASE_MANIFEST_PATH))?, before);
            let signature = fs::read(stage.join(RELEASE_SIGNATURE_PATH))?;
            assert_eq!(signature, sign_release_manifest(&before, &pkcs8)?);
            assert!(Package::open_verified_for(&signed, os, ARCH, &[other]).is_err());
            let verified = Package::open_verified_for(&signed, os, ARCH, &[public])?;
            assert_eq!(
                verified.key_id(),
                gsm_release_package::release_key_id(&public)
            );
            if os == OS {
                let mut release = Release {
                    stage: stage.clone(),
                    archive: signed.clone(),
                    archive_sha256: digest(&signed)?,
                    setup_entry: PathBuf::new(),
                    components: vec![],
                };
                release.verify_for_development(&public)?;
                assert!(release.verify_for_development(&other).is_err());
                release.archive_sha256 = unsigned_sha.clone();
                assert!(release.verify_for_development(&public).is_err());
            }
            assert!(verified.manifest().files.is_empty());
            let staging = verified.stage(&["gsm-agent"])?;
            assert_eq!(fs::read(staging.path().join(name))?, b"test Agent payload");

            let offline = temp.path().join(format!("{os}-offline"));
            let offline_sha = sign_archive(&unsigned, &offline, &unsigned_sha, &pkcs8)?;
            assert_eq!(offline_sha, digest(&offline)?);
            Package::open_verified(&offline, &[public])?.verify_payloads()?;
            assert_eq!(digest(&unsigned)?, unsigned_sha);
            let failed = temp.path().join(format!("{os}-failed"));
            assert!(sign_archive(&signed, &failed, &digest(&signed)?, &pkcs8).is_err());
            assert!(sign_archive(&unsigned, &offline, &unsigned_sha, &pkcs8).is_err());
            assert!(sign_archive(&unsigned, &failed, &"0".repeat(64), &pkcs8).is_err());
            fs::write(stage.join(name), b"altered")?;
            let altered = temp.path().join(format!("{os}-altered"));
            bundle(&stage, &altered, &[name, RELEASE_MANIFEST_PATH], os)?;
            assert!(sign_archive(&altered, &failed, &digest(&altered)?, &pkcs8).is_err());
            bundle(
                &stage,
                &altered,
                &[name, RELEASE_MANIFEST_PATH, RELEASE_SIGNATURE_PATH],
                os,
            )?;
            assert!(
                Package::open_verified_for(&altered, os, ARCH, &[public])?
                    .verify_payloads()
                    .is_err()
            );
            let missing_key = temp.path().join("sensitive-test-path-not-to-log");
            assert!(
                !format!("{:#}", read_signing_key(&missing_key).unwrap_err())
                    .contains("sensitive-test-path-not-to-log")
            );
            assert!(!failed.exists());
        }
        Ok(())
    }

    #[test]
    fn both_archive_formats_use_relative_entries() -> Result<()> {
        use std::io::Read;
        let temp = tempfile::tempdir()?;
        fs::create_dir(temp.path().join("bin"))?;
        fs::write(temp.path().join("bin/x"), b"data")?;
        let zip = temp.path().join("x.zip");
        bundle(temp.path(), &zip, &["bin/x"], "windows")?;
        let mut archive = zip::ZipArchive::new(File::open(zip)?)?;
        let mut data = Vec::new();
        archive.by_name("bin/x")?.read_to_end(&mut data)?;
        assert_eq!(data, b"data");
        let tar = temp.path().join("x.tar.gz");
        bundle(temp.path(), &tar, &["bin/x"], "linux")?;
        let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(File::open(tar)?));
        let mut entries = archive.entries()?;
        let mut entry = entries.next().context("缺少 TAR 条目")??;
        assert_eq!(entry.path()?.as_ref(), Path::new("bin/x"));
        data.clear();
        entry.read_to_end(&mut data)?;
        assert_eq!(data, b"data");
        assert!(entries.next().is_none());
        Ok(())
    }
}
