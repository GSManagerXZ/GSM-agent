use crate::{
    archive::Component,
    install,
    platform::{self, panel as os},
    state::{self, Build},
};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::{
    fs,
    net::SocketAddr,
    path::{Path, PathBuf},
    thread,
    time::{Duration, Instant},
};

pub const ID: &str = "gsm-panel";
pub const LISTEN: &str = "127.0.0.1:2080";
pub const SETTINGS: &str = "settings.json";

#[derive(Debug, Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Network {
    pub listen: SocketAddr,
    pub tls_cert: Option<PathBuf>,
    pub tls_key: Option<PathBuf>,
    pub external_https: bool,
}

impl Default for Network {
    fn default() -> Self {
        Self {
            listen: LISTEN.parse().expect("默认面板地址应有效"),
            tls_cert: None,
            tls_key: None,
            external_https: false,
        }
    }
}

impl Network {
    fn validate(&self) -> Result<()> {
        ensure!(self.listen.port() != 0, "面板端口不能为 0");
        ensure!(
            self.tls_cert.is_some() == self.tls_key.is_some(),
            "原生 HTTPS 必须同时指定证书和私钥"
        );
        for path in [&self.tls_cert, &self.tls_key].into_iter().flatten() {
            ensure!(
                path.is_absolute()
                    && path
                        .to_str()
                        .is_some_and(|text| !text.chars().any(char::is_control)),
                "证书与私钥需使用无控制字符的绝对路径"
            );
        }
        Ok(())
    }
    pub fn url(&self) -> String {
        let mut address = self.listen;
        if address.ip().is_unspecified() {
            address.set_ip(if address.is_ipv4() {
                std::net::Ipv4Addr::LOCALHOST.into()
            } else {
                std::net::Ipv6Addr::LOCALHOST.into()
            });
        }
        format!(
            "{}://{address}/",
            if self.tls_cert.is_some() {
                "https"
            } else {
                "http"
            }
        )
    }
}

pub fn network() -> Result<Network> {
    let result = if os::owned()? {
        state::read::<Network>(&child_path(SETTINGS)?)?.unwrap_or_default()
    } else {
        Network::default()
    };
    result.validate()?;
    Ok(result)
}

pub fn reconfigure(next: Network) -> Result<()> {
    let _lock = platform::installation_lock()?;
    ensure!(!pending()?, "请先恢复面板安装事务");
    let build = record()?.context("尚未安装面板")?;
    state::verify_digest(&binary()?, &build.build.digest)?;
    next.validate()?;
    let old = network()?;
    if old == next {
        return Ok(());
    }
    let candidate = child_path("settings-candidate.json")?;
    state::write_settings(&candidate, &next)?;
    let checked = os::command(&binary()?)?
        .env("GSM_PANEL_SETTINGS", &candidate)
        .arg("check-network")
        .output();
    state::remove_file(&candidate)?;
    let checked = checked.context("无法验证面板网络配置")?;
    ensure!(
        checked.status.success(),
        "面板配置未通过检查：{}",
        String::from_utf8_lossy(&checked.stderr).trim()
    );
    let running = os::pid()?.is_some();
    if running {
        os::stop()?;
    }
    let path = child_path(SETTINGS)?;
    let result = state::write_settings(&path, &next)
        .and_then(|()| if running { start_build(&build) } else { Ok(()) });
    if let Err(error) = result {
        os::stop()?;
        state::write_settings(&path, &old)?;
        if running {
            start_build(&build).context("新配置未生效，已恢复原配置但未能重新启动")?;
        }
        return Err(error).context("新配置未生效，已恢复原配置");
    }
    status()
}

#[derive(Debug, Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Record {
    pub build: Build,
    schema: u32,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Update {
    old: Option<Record>,
    next: Record,
    running: bool,
}

impl Record {
    fn validate(&self) -> Result<()> {
        ensure!(
            state::valid_digest(&self.build.digest)
                && self.schema > 0
                && !self.build.version.is_empty()
                && self.build.version.len() <= 100
                && !self.build.version.chars().any(char::is_control),
            "面板安装记录中的版本、摘要或数据库格式无效"
        );
        Ok(())
    }
}

fn child_path(name: &str) -> Result<PathBuf> {
    Ok(os::root()?.join(name))
}
fn binary() -> Result<PathBuf> {
    child_path(&state::executable(ID))
}
fn record_path() -> Result<PathBuf> {
    child_path("install.json")
}
fn update_path() -> Result<PathBuf> {
    child_path("transaction.json")
}
fn backup(record: &Record) -> Result<PathBuf> {
    child_path(&format!(
        "build-{}{}",
        record.build.digest,
        std::env::consts::EXE_SUFFIX
    ))
}

pub fn record() -> Result<Option<Record>> {
    if !os::owned()? {
        return Ok(None);
    }
    let found = state::read::<Record>(&record_path()?)?;
    if let Some(record) = &found {
        record.validate()?;
    }
    Ok(found)
}

fn pending_update() -> Result<Option<Update>> {
    if !os::owned()? {
        return Ok(None);
    }
    let found = state::read::<Update>(&update_path()?)?;
    if let Some(tx) = &found {
        tx.next.validate()?;
        if let Some(old) = &tx.old {
            old.validate()?;
            compatible(Some(old), &tx.next)?;
        }
        ensure!(
            tx.old.is_some() || !tx.running,
            "首次安装不能记录旧运行状态"
        );
    }
    Ok(found)
}

pub fn pending() -> Result<bool> {
    Ok(pending_update()?.is_some())
}

fn compatible(old: Option<&Record>, next: &Record) -> Result<()> {
    if let Some(old) = old {
        ensure!(
            old.schema == next.schema,
            "候选数据库格式为 {}，已装格式为 {}；本入口只切换相同格式，未停止面板。请先备份并使用支持迁移的发行版",
            next.schema,
            old.schema
        );
    }
    Ok(())
}

pub fn candidate(component: &Component) -> Result<Record> {
    ensure!(
        component.id == ID && component.kind == "panel",
        "离线包未提供可安装的面板"
    );
    let result = Record {
        build: install::component_build(component)?,
        schema: component.panel_schema.context("面板清单缺少数据库格式")?,
    };
    result.validate()?;
    Ok(result)
}

fn verify_metadata(path: &Path, expected: &Record) -> Result<()> {
    #[derive(Deserialize)]
    struct Info {
        version: String,
        schema: u32,
    }
    state::verify_digest(path, &expected.build.digest)?;
    let result = os::command(path)?
        .arg("release-info")
        .output()
        .context("无法核对面板候选制品")?;
    ensure!(
        result.status.success(),
        "面板候选未通过静态检查：{}",
        String::from_utf8_lossy(&result.stderr).trim()
    );
    let info: Info = serde_json::from_slice(&result.stdout).context("面板候选返回无效构建信息")?;
    ensure!(
        info.version == expected.build.version && info.schema == expected.schema,
        "面板程序的版本或数据库格式与清单不符"
    );
    Ok(())
}

fn cache(src: &Path, build: &Record) -> Result<PathBuf> {
    let path = backup(build)?;
    if !state::regular(&path)? {
        state::publish_binary(src, &path, &build.build.digest, false)?;
    }
    state::verify_digest(&path, &build.build.digest)?;
    Ok(path)
}

fn install_binary(build: &Record) -> Result<()> {
    let dest = binary()?;
    if state::verify_digest(&dest, &build.build.digest).is_ok() {
        return Ok(());
    }
    let src = backup(build)?;
    state::publish_binary(&src, &dest, &build.build.digest, true)
}

fn clear_verified_backup(build: &Record) -> Result<()> {
    let path = backup(build)?;
    if state::regular(&path)? {
        state::verify_digest(&path, &build.build.digest)?;
        state::remove_file(&path)?;
    }
    Ok(())
}

fn finalize_update(tx: &Update) -> Result<()> {
    state::remove_file(&update_path()?)?;
    for build in std::iter::once(&tx.next).chain(&tx.old) {
        if let Err(error) = clear_verified_backup(build) {
            eprintln!("面板事务已收尾，但暂存副本清理失败：{error:#}");
        }
    }
    Ok(())
}

pub fn apply_locked(candidate: Record, source: &Path) -> Result<()> {
    ensure!(!pending()?, "面板有未完成事务，请先恢复");
    let old = record()?;
    compatible(old.as_ref(), &candidate)?;
    if old.as_ref() == Some(&candidate) {
        state::verify_digest(&binary()?, &candidate.build.digest)?;
        println!("面板已是同版本、同构建；未重启。");
        return Ok(());
    }
    if let Some(old) = &old {
        state::verify_digest(&binary()?, &old.build.digest)?;
    } else {
        ensure!(
            !state::regular(&binary()?)?,
            "存在没有安装记录的面板程序；不会覆盖"
        );
    }
    os::prepare()?;
    let running = old.is_some() && os::pid()?.is_some();
    let settings = child_path(SETTINGS)?;
    if !state::regular(&settings)? {
        state::write_settings(&settings, &Network::default())?;
    }
    network()?;
    let staged = cache(source, &candidate)?;
    if let Err(error) = verify_metadata(&staged, &candidate) {
        clear_verified_backup(&candidate)?;
        return Err(error);
    }
    if let Some(old) = &old {
        cache(&binary()?, old)?;
    }
    let tx = Update {
        old,
        next: candidate,
        running,
    };
    state::write(&update_path()?, &tx)?;
    let outcome = (|| -> Result<()> {
        os::stop()?;
        install_binary(&tx.next)?;
        os::register()?;
        if tx.old.is_none() {
            ensure!(
                os::command(&binary()?)?
                    .args(["init-admin", "--if-needed"])
                    .status()?
                    .success(),
                "面板管理员初始化未完成"
            );
        }
        if tx.running || tx.old.is_none() {
            start_build(&tx.next)?;
        }
        state::write(&record_path()?, &tx.next)?;
        finalize_update(&tx)?;
        Ok(())
    })();
    if let Err(error) = outcome {
        recover_locked().context(format!(
            "面板安装或更新失败（{error:#}），自动恢复未完成；请重开入口恢复"
        ))?;
        return Err(error).context("面板未完成本次切换，已按安装记录恢复");
    }
    println!(
        "面板 {} 已应用；{}。",
        tx.next.build.version,
        if tx.running || tx.old.is_none() {
            "已验证就绪"
        } else {
            "保持停止"
        }
    );
    Ok(())
}

pub fn recover() -> Result<()> {
    let _lock = platform::installation_lock()?;
    recover_locked()
}

fn recovery_committed(current: Option<&Record>, tx: &Update) -> Result<bool> {
    if current == Some(&tx.next) {
        return Ok(true);
    }
    ensure!(
        current == tx.old.as_ref(),
        "面板记录与待恢复事务都不匹配；不会更改程序和数据"
    );
    Ok(false)
}

fn recover_locked() -> Result<()> {
    let Some(tx) = pending_update()? else {
        return Ok(());
    };
    let current = record()?;
    if recovery_committed(current.as_ref(), &tx)? {
        state::verify_digest(&binary()?, &tx.next.build.digest)?;
        if tx.running || tx.old.is_none() {
            start_build(&tx.next)?;
        }
    } else {
        verify_known_binary(&tx)?;
        os::stop()?;
        if let Some(old) = &tx.old {
            install_binary(old)?;
            os::register()?;
            if tx.running {
                start_build(old)?;
            }
        } else {
            os::unregister()?;
            state::remove_file(&binary()?)?;
        }
    }
    finalize_update(&tx)
}

fn verify_known_binary(tx: &Update) -> Result<()> {
    let path = binary()?;
    if state::regular(&path)?
        && !tx
            .old
            .as_ref()
            .is_some_and(|old| state::verify_digest(&path, &old.build.digest).is_ok())
    {
        state::verify_digest(&path, &tx.next.build.digest)?;
    }
    Ok(())
}

pub fn status() -> Result<()> {
    let Some(record) = record()? else {
        return Ok(());
    };
    state::verify_digest(&binary()?, &record.build.digest)
        .context("安装记录存在，但面板载荷缺失或摘要不匹配")?;
    let message = match os::pid()? {
        Some(pid) => match probe(pid, &record.build.version) {
            Ok(()) => format!("运行中，PID {pid}，{}", network()?.url()),
            Err(error) => format!("PID {pid} 已启动但未就绪：{error:#}"),
        },
        None => "已停止".into(),
    };
    println!(
        "面板 {}：{message}\nSHA-256：{}",
        record.build.version, record.build.digest
    );
    Ok(())
}

pub fn power(action: &str) -> Result<()> {
    let _lock = platform::installation_lock()?;
    ensure!(!pending()?, "请先恢复未完成的面板事务");
    let build = record()?.context("尚未安装面板")?;
    match action {
        "start" => start_build(&build)?,
        "stop" => os::stop()?,
        "restart" => {
            state::verify_digest(&binary()?, &build.build.digest)?;
            os::stop()?;
            start_build(&build)?;
        }
        _ => anyhow::bail!("未知面板电源操作"),
    }
    status()
}

pub fn refresh_runtime() -> Result<()> {
    let _lock = platform::installation_lock()?;
    ensure!(!pending()?, "请先恢复未完成的面板事务");
    let build = record()?.context("尚未安装面板")?;
    state::verify_digest(&binary()?, &build.build.digest)?;
    os::prepare()?;
    network()?;
    os::register()?;
    println!("已核对面板运行环境，未改变运行或停止状态。");
    status()
}

pub fn remove(erase: bool) -> Result<()> {
    let _lock = platform::installation_lock()?;
    ensure!(!pending()?, "请先恢复未完成的面板事务");
    let build = record()?.context("尚未安装面板")?;
    let path = binary()?;
    if state::regular(&path)? {
        state::verify_digest(&path, &build.build.digest)?;
    }
    os::stop()?;
    os::unregister()?;
    state::remove_file(&path)?;
    if erase {
        os::remove_data()?;
    }
    state::remove_file(&record_path()?)?;
    println!(
        "面板已卸载；{}。",
        if erase {
            "已清理面板数据"
        } else {
            "保留面板数据"
        }
    );
    Ok(())
}

fn start_build(build: &Record) -> Result<()> {
    state::verify_digest(&binary()?, &build.build.digest)?;
    os::register()?;
    os::start()?;
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let result = os::pid()?
            .context("面板进程未运行")
            .and_then(|pid| probe(pid, &build.build.version));
        if result.is_ok() {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return result.context("面板就绪检查超时，请检查监听端口和启动日志");
        }
        thread::sleep(Duration::from_millis(150));
    }
}

fn probe(pid: u32, version: &str) -> Result<()> {
    let result = os::command(&binary()?)?
        .args(["probe", &pid.to_string(), version])
        .output()?;
    ensure!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr).trim()
    );
    Ok(())
}

pub(super) fn clear_data(path: &Path) -> Result<()> {
    if state::directory(path)? {
        fs::remove_dir_all(path)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn build(version: &str, schema: u32) -> Record {
        Record {
            build: Build {
                version: version.into(),
                digest: "a".repeat(64),
            },
            schema,
        }
    }

    #[test]
    fn changed_schema_never_switches_and_same_schema_can_recover() -> Result<()> {
        let old = build("1", 1);
        let next = build("2", 1);
        assert!(compatible(Some(&old), &build("2", 2)).is_err());
        compatible(Some(&old), &next)?;
        let tx = Update {
            old: Some(old.clone()),
            next: next.clone(),
            running: true,
        };
        assert!(!recovery_committed(Some(&old), &tx)?);
        assert!(recovery_committed(Some(&next), &tx)?);
        assert!(recovery_committed(Some(&build("3", 1)), &tx).is_err());
        assert!(recovery_committed(None, &tx).is_err());
        Ok(())
    }
}
