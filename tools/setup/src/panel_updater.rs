//! 面板网页交接只在安装器内验信和对账；切换仍由面板安装事务持有。
use crate::{
    panel::{self, Record},
    platform::{self, panel as os},
    state,
};
use anyhow::{Context, Result, ensure};
use gsm_release_package::{Package, ReleasePublicKey, Staged, VerifiedPackage};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    env::consts::{ARCH, OS},
    fs::{self, File},
    io::{self, Read, Write},
    path::{Path, PathBuf},
};

pub(crate) const COMMAND: &str = "--panel-package-update";
pub(crate) const ENV: &str = "GSM_PANEL_UPDATER_DIR";
const INBOX: &str = "inbox";
const RESULTS: &str = "results";
const WORK: &str = "private";
const TRUST: &str = "trust.hex";
const REQUEST: &str = "request.json";
const RAW_REQUEST: &str = "claimed-request.json";
const INTENT: &str = "intent.json";
const ARCHIVE: &str = "claimed.archive";
const MAX_ARCHIVE: u64 = 1024 * 1024 * 1024;
const MAX_REQUEST: u64 = 4096;

pub(crate) fn directory() -> Result<PathBuf> {
    Ok(os::root()?.join("updater"))
}

pub(crate) fn executable() -> Result<PathBuf> {
    Ok(directory()?.join(state::executable("gsm-panel-updater")))
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Request {
    id: String,
    archive_sha256: String,
    expected_panel_sha256: String,
    component_sha256: String,
}

impl Request {
    fn validate(&self) -> Result<()> {
        ensure!(
            hex(&self.id, 32)
                && [
                    &self.archive_sha256,
                    &self.expected_panel_sha256,
                    &self.component_sha256
                ]
                .into_iter()
                .all(|value| state::valid_digest(value)),
            "面板更新交接编号或摘要不是规范小写十六进制"
        );
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum Status {
    Succeeded,
    Failed,
    RolledBack,
    RecoveryRequired,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Receipt {
    id: String,
    archive_sha256: String,
    status: Status,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Intent {
    previous: Record,
    candidate: Record,
}

fn hex(text: &str, size: usize) -> bool {
    text.len() == size
        && text
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

pub(crate) fn parse_key(text: &str) -> Result<ReleasePublicKey> {
    let text = text.trim_end_matches(['\r', '\n']);
    ensure!(
        hex(text, 64),
        "受信发行公钥须为 64 位小写十六进制（原始 32 字节 Ed25519 公钥）"
    );
    let mut key = [0; 32];
    for (i, byte) in key.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&text[i * 2..i * 2 + 2], 16)?;
    }
    Ok(key)
}

pub(super) fn deploy_locked() -> Result<()> {
    ensure!(ARCH == "x86_64", "面板网页更新执行器仅支持 x86_64");
    let root = directory()?;
    ensure!(os::updater_layout(&root, true)?, "面板更新目录部署未完成");
    let source = std::env::current_exe()?;
    let target = executable()?;
    let mut digest = Sha256::new();
    io::copy(&mut File::open(&source)?, &mut digest)?;
    let digest = format!("{:x}", digest.finalize());
    let exists = os::updater_file(&target)?;
    if !exists || state::verify_digest(&target, &digest).is_err() {
        state::publish_binary(&source, &target, &digest, exists)?;
    }
    os::register_updater(&root)
}

pub(super) fn write_trust_locked(key: Option<&str>) -> Result<()> {
    let root = directory()?;
    let path = root.join(TRUST);
    os::updater_file(&path)?;
    if let Some(key) = key {
        parse_key(key)?;
        let mut temp = tempfile::NamedTempFile::new_in(&root)?;
        writeln!(temp, "{key}")?;
        os::updater_readable(temp.as_file())?;
        temp.as_file().sync_all()?;
        os::move_updater_file(&temp.into_temp_path(), &path, true)?;
    } else {
        state::remove_file(&path)?;
    }
    sync_dir(&root)
}

pub(super) fn pending() -> Result<bool> {
    if !os::owned()? {
        return Ok(false);
    }
    let root = directory()?;
    if !os::updater_layout(&root, false)? {
        return Ok(false);
    }
    let work = root.join(WORK);
    Ok(present(&work.join(REQUEST))?
        || present(&work.join(RAW_REQUEST))?
        || present(&root.join(INBOX).join(REQUEST))?)
}

pub(super) fn ensure_idle() -> Result<()> {
    ensure!(
        !pending()?,
        "面板仍有网页更新交接；请等待执行器或从菜单 8 恢复"
    );
    Ok(())
}

pub(super) fn remove_locked() -> Result<()> {
    let root = directory()?;
    if !os::updater_layout(&root, false)? {
        return Ok(());
    }
    os::unregister_updater(&root)?;
    for path in [root.join(TRUST), executable()?] {
        if os::updater_file(&path)? {
            state::remove_file(&path)?;
        }
    }
    for entry in fs::read_dir(root.join(RESULTS))? {
        let entry = entry?;
        if entry
            .file_name()
            .to_str()
            .and_then(|name| name.strip_suffix(".json"))
            .is_some_and(|id| hex(id, 32))
            && os::updater_file(&entry.path())?
        {
            state::remove_file(&entry.path())?;
        }
    }
    // inbox 是专门分配给该交接的目录，服务已停止；递归删除不会跟随子链接。
    fs::remove_dir_all(root.join(INBOX))?;
    for path in [root.join(RESULTS), root.join(WORK), root] {
        state::remove_empty_dir(&path)?;
    }
    Ok(())
}

pub(super) fn run() -> Result<()> {
    let _lock = platform::installation_lock()?;
    let binary = executable()?;
    ensure!(
        os::owned()?
            && os::updater_file(&binary)?
            && std::env::current_exe()?.canonicalize()? == binary.canonicalize()?,
        "只能从统一安装入口登记的固定面板更新执行器运行"
    );
    process_locked(true)
}

pub(super) fn recover_locked() -> Result<()> {
    process_locked(false)
}

fn process_locked(execute: bool) -> Result<()> {
    if !os::owned()? {
        return Ok(());
    }
    let root = directory()?;
    if !os::updater_layout(&root, false)? {
        return Ok(());
    }
    let inbox = root.join(INBOX);
    let work = root.join(WORK);
    let claim = work.join(REQUEST);
    let raw = work.join(RAW_REQUEST);
    let fresh = !present(&claim)? && !present(&raw)?;
    if fresh && !claim_input(&inbox, REQUEST, &raw)? {
        return Ok(());
    }
    let request = match state::read::<Request>(&claim)? {
        Some(request) => {
            request.validate()?;
            request
        }
        None => match read_request(&raw) {
            Ok(request) => {
                // 原文件仍可能有写句柄；对账只认安装器写入的快照。
                write_json(&claim, &request, false, false)?;
                request
            }
            Err(error) => {
                // 无有效编号时不能生成回执；移走坏请求后系统不会反复激活它。
                discard(&raw)?;
                sync_dir(&work)?;
                return Err(error);
            }
        },
    };
    let archive = work.join(ARCHIVE);
    if !present(&archive)? {
        claim_input(&inbox, &format!("{}.archive", request.id), &archive)?;
    }
    let receipt = root.join(RESULTS).join(format!("{}.json", request.id));
    if os::updater_file(&receipt)? {
        let existing: Receipt = state::read(&receipt)?.context("回执文件不可读")?;
        if existing.id != request.id || existing.archive_sha256 != request.archive_sha256 {
            cleanup(&work)?;
            anyhow::bail!("已有面板更新编号被用于不同归档；保留原有回执");
        }
        return cleanup(&work);
    }
    let intent_path = work.join(INTENT);
    let status = if !fresh || !execute {
        match state::read::<Intent>(&intent_path)? {
            Some(intent) => reconcile(&intent),
            None => Status::Failed, // 尚未开始切换，不重放已认领或由本机取消的请求。
        }
    } else {
        match apply(&root, &archive, &intent_path, &request) {
            Ok(()) => Status::Succeeded,
            Err(error) => {
                eprintln!("面板网页更新未完成：{error:#}");
                match state::read::<Intent>(&intent_path)? {
                    Some(intent) => reconcile(&intent),
                    None => Status::Failed,
                }
            }
        }
    };
    write_json(
        &receipt,
        &Receipt {
            id: request.id,
            archive_sha256: request.archive_sha256,
            status,
        },
        true,
        false,
    )?;
    cleanup(&work)
}

fn read_request(path: &Path) -> Result<Request> {
    let mut bytes = Vec::new();
    read_intake(path, MAX_REQUEST, |file| {
        file.take(MAX_REQUEST + 1).read_to_end(&mut bytes)?;
        ensure!(
            bytes.len() as u64 <= MAX_REQUEST,
            "面板更新交接超过大小上限"
        );
        Ok(())
    })?;
    decode_request(&bytes)
}

fn decode_request(bytes: &[u8]) -> Result<Request> {
    let request: Request = serde_json::from_slice(bytes).context("面板更新交接 JSON 无效")?;
    request.validate()?;
    Ok(request)
}

fn read_intake<T>(path: &Path, max: u64, read: impl FnOnce(File) -> Result<T>) -> Result<T> {
    let input = os::updater_input(path).context("交接文件必须是普通文件，不接受链接")?;
    let before = input.metadata()?;
    ensure!(before.len() <= max, "交接文件超过大小上限");
    let result = read(input.try_clone()?)?;
    ensure!(
        os::same_input(&before, &input, path)?,
        "交接文件在读取时发生变化"
    );
    Ok(result)
}

fn trust(root: &Path) -> Result<ReleasePublicKey> {
    let path = root.join(TRUST);
    ensure!(
        os::updater_file(&path)?,
        "未配置受信发行公钥；请从本机安装入口配置"
    );
    let mut text = String::new();
    File::open(&path)?.take(129).read_to_string(&mut text)?;
    ensure!(text.len() <= 128, "受信发行公钥文件超过上限");
    parse_key(&text)
}

fn apply(root: &Path, archive: &Path, intent_path: &Path, request: &Request) -> Result<()> {
    ensure!(!panel::pending()?, "上次面板安装事务尚未恢复");
    let previous = panel::record()?.context("没有已登记的面板安装")?;
    ensure!(
        previous.build.digest == request.expected_panel_sha256,
        "已装面板构建已变化，请重新预检"
    );
    panel::verify_running(&previous)?;
    let key = trust(root)?;
    let package = read_intake(archive, MAX_ARCHIVE, |file| {
        Package::open_verified_file_for(file, OS, ARCH, &[key])
    })?;
    let (candidate, staged, source) = stage(&package, &previous, request)?;
    if previous == candidate {
        return Ok(());
    }
    let intent = Intent {
        previous,
        candidate: candidate.clone(),
    };
    panel::apply_locked_with(candidate, &staged.path().join(source), true, || {
        write_json(intent_path, &intent, false, false)
    })
}

fn stage(
    package: &VerifiedPackage,
    previous: &Record,
    request: &Request,
) -> Result<(Record, Staged, String)> {
    ensure!(
        package.fingerprint() == request.archive_sha256,
        "归档与交接的整包摘要不符"
    );
    let component = package
        .manifest()
        .components
        .iter()
        .find(|item| item.id == panel::ID)
        .context("发行包没有面板组件")?;
    let candidate = panel::candidate(component)?;
    ensure!(
        candidate.build.digest == request.component_sha256,
        "面板候选与交接的载荷摘要不符"
    );
    panel::compatible(Some(previous), &candidate)?;
    let staged = package.stage(&[panel::ID])?;
    state::verify_digest(
        &staged.path().join(&component.path),
        &candidate.build.digest,
    )?;
    Ok((candidate, staged, component.path.clone()))
}

fn reconcile(intent: &Intent) -> Status {
    let result = (|| -> Result<Status> {
        panel::recover_locked()?;
        let current = panel::record()?.context("恢复后缺少面板安装记录")?;
        let status = recovered_build(&current, intent)?;
        panel::restore_running(&current)?;
        Ok(status)
    })();
    match result {
        Ok(status) => status,
        Err(error) => {
            eprintln!("面板更新需要从本机安装入口恢复：{error:#}");
            Status::RecoveryRequired
        }
    }
}

fn recovered_build(current: &Record, intent: &Intent) -> Result<Status> {
    if current == &intent.candidate {
        Ok(Status::Succeeded)
    } else if current == &intent.previous {
        Ok(Status::RolledBack)
    } else {
        anyhow::bail!("已装构建不属于本次更新事务，不据此声明成功或回退")
    }
}

fn present(path: &Path) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.into()),
    }
}

fn claim_input(inbox: &Path, name: &str, target: &Path) -> Result<bool> {
    // 父目录不可替换；原子移走路径本身，不跟随其中的链接。
    match os::move_updater_file(&inbox.join(name), target, false) {
        Ok(()) => {
            sync_dir(target.parent().unwrap())?;
            sync_dir(inbox)?;
            Ok(true)
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error).context("无法隔离面板网页更新交接"),
    }
}

fn discard(path: &Path) -> Result<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() => fs::remove_dir_all(path)?,
        #[cfg(windows)]
        Ok(meta) if std::os::windows::fs::FileTypeExt::is_symlink_dir(&meta.file_type()) => {
            fs::remove_dir(path)?
        }
        Ok(_) => fs::remove_file(path)?,
        Err(error) if error.kind() == io::ErrorKind::NotFound => (),
        Err(error) => return Err(error.into()),
    }
    Ok(())
}

fn cleanup(work: &Path) -> Result<()> {
    for name in [ARCHIVE, RAW_REQUEST, INTENT, REQUEST] {
        discard(&work.join(name))?;
    }
    sync_dir(work)
}

pub(crate) fn sync_dir(path: &Path) -> Result<()> {
    #[cfg(unix)]
    File::open(path)?.sync_all()?;
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

pub(super) fn write_json(
    path: &Path,
    item: &impl Serialize,
    readable: bool,
    replace: bool,
) -> Result<()> {
    let parent = path.parent().context("面板更新记录没有父目录")?;
    state::regular(path)?;
    let mut temp = tempfile::NamedTempFile::new_in(parent)?;
    serde_json::to_writer(temp.as_file_mut(), item)?;
    if readable {
        os::updater_readable(temp.as_file())?;
    }
    temp.as_file().sync_all()?;
    os::move_updater_file(&temp.into_temp_path(), path, replace)?;
    sync_dir(parent)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn request() -> Request {
        Request {
            id: "ab".repeat(16),
            archive_sha256: "11".repeat(32),
            expected_panel_sha256: "22".repeat(32),
            component_sha256: "33".repeat(32),
        }
    }

    #[test]
    fn accepts_only_go_handoff_fields_and_canonical_public_key() -> Result<()> {
        let request = request();
        let good = serde_json::to_value(&request)?;
        assert_eq!(decode_request(&serde_json::to_vec(&good)?)?.id, request.id);
        for (name, bad) in [
            ("id", "../outside"),
            ("command", "anything"),
            ("archiveSha256", "ab"),
            ("expectedPanelSha256", "not a digest"),
            (
                "componentSha256",
                "ABABABABABABABABABABABABABABABABABABABABABABABABABABABABABABABAB",
            ),
        ] {
            let mut broken = good.clone();
            broken[name] = json!(bad);
            assert!(decode_request(&serde_json::to_vec(&broken)?).is_err());
        }
        assert_eq!(parse_key(&format!("{}\r\n", "ab".repeat(32)))?, [0xab; 32]);
        assert!(parse_key(&format!(" {}", "ab".repeat(32))).is_err());
        assert!(parse_key(&"AB".repeat(32)).is_err());
        Ok(())
    }

    #[test]
    fn isolated_handoff_does_not_replace_terminal_receipt() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let inbox = temp.path().join("inbox");
        let work = temp.path().join("private");
        fs::create_dir(&inbox)?;
        fs::create_dir(&work)?;
        let request = request();
        write_json(&inbox.join(REQUEST), &request, false, false)?;
        assert!(claim_input(&inbox, REQUEST, &work.join(RAW_REQUEST))?);
        assert!(!inbox.join(REQUEST).exists());
        let receipt = temp.path().join("receipt.json");
        let mut item = Receipt {
            id: request.id,
            archive_sha256: request.archive_sha256,
            status: Status::RolledBack,
        };
        write_json(&receipt, &item, true, false)?;
        item.status = Status::Succeeded;
        assert!(write_json(&receipt, &item, true, false).is_err());
        cleanup(&work)?;
        let result: Receipt = state::read(&receipt)?.unwrap();
        assert_eq!(result.status, Status::RolledBack);
        assert_eq!(result.archive_sha256, item.archive_sha256);
        assert_eq!(serde_json::to_value(result)?["status"], "rolled_back");
        Ok(())
    }

    #[test]
    fn interrupted_switch_accepts_only_exact_recorded_builds() -> Result<()> {
        let record = |digest: &str| -> Result<Record> {
            Ok(serde_json::from_value(
                json!({"schema": 1, "build": {"version": "1.0.0", "digest": digest.repeat(32)}}),
            )?)
        };
        let intent = Intent {
            previous: record("11")?,
            candidate: record("22")?,
        };
        assert_eq!(
            recovered_build(&intent.previous, &intent)?,
            Status::RolledBack
        );
        assert_eq!(
            recovered_build(&intent.candidate, &intent)?,
            Status::Succeeded
        );
        assert!(recovered_build(&record("33")?, &intent).is_err());
        Ok(())
    }
}
