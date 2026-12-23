use crate::model::*;
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs::{self, File},
    io::Write,
    path::{Path, PathBuf},
};

pub fn directory(state: &Path) -> Result<PathBuf> {
    // 宿主已核验节点目录的私有 ACL；Windows 子目录和文件继承 SYSTEM/运行账户权限。
    let root = state.join("network.tunnel");
    let mut builder = fs::DirBuilder::new();
    builder.recursive(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    if let Err(e) = builder.create(&root)
        && e.kind() != std::io::ErrorKind::AlreadyExists
    {
        return Err(e.into());
    }
    let meta = fs::symlink_metadata(&root)?;
    ensure!(
        meta.is_dir() && root.canonicalize()? == root,
        "穿透状态目录不是节点私有目录的直接子目录"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        ensure!(meta.mode() & 0o077 == 0, "穿透目录权限过宽，请恢复私有权限");
    }
    Ok(root)
}

pub fn publish(path: &Path, data: &[u8]) -> Result<()> {
    let mut tmp = tempfile::NamedTempFile::new_in(path.parent().unwrap())?;
    tmp.write_all(data)?;
    tmp.as_file().sync_all()?;
    tmp.persist(path)?;
    Ok(())
}
pub fn load<T: DeserializeOwned + Default>(path: &Path) -> Result<T> {
    match fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map_err(|_| anyhow::anyhow!("穿透配置损坏或版本不兼容，请恢复备份，不会覆盖原文件")),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(T::default()),
        Err(e) => Err(e.into()),
    }
}
#[derive(Clone, Default, Serialize, Deserialize)]
struct Private {
    node: String,
    targets: BTreeMap<String, (String, Target)>,
    saves: BTreeMap<String, (String, Value)>,
}
#[derive(Clone, Default, Serialize, Deserialize)]
struct Ledger {
    tunnels: BTreeMap<String, Tunnel>,
    deleted: BTreeMap<String, Value>,
}
pub struct Store {
    root: PathBuf,
    _owner: File,
    private: Private,
    ledger: Ledger,
    pub targets: BTreeMap<String, Observation>,
    pub observations: BTreeMap<String, Observation>,
}
impl Store {
    pub fn open(root: &Path) -> Result<Option<Self>> {
        let owner = File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(root.join("owner.lock"))?;
        match owner.try_lock() {
            Ok(()) => {}
            Err(std::fs::TryLockError::WouldBlock) => return Ok(None),
            Err(e) => return Err(e.into()),
        }
        // 崩溃时 TempDir 析构不运行。仅清理插件独占的随机运行目录中的已知临时文件。
        for entry in fs::read_dir(root)? {
            let entry = entry?;
            if !entry.file_type()?.is_dir()
                || !entry
                    .file_name()
                    .to_string_lossy()
                    .strip_prefix("run-")
                    .is_some_and(|s| s.len() == 20 && s.bytes().all(|b| b.is_ascii_alphanumeric()))
            {
                continue;
            }
            let dir = entry.path();
            ensure!(dir.canonicalize()? == dir, "运行目录发生重定向，已停止清理");
            for leaf in ["frpc.toml", "token", "ca.pem"] {
                if let Err(e) = fs::remove_file(dir.join(leaf))
                    && e.kind() != std::io::ErrorKind::NotFound
                {
                    return Err(e.into());
                }
            }
            if let Err(e) = fs::remove_dir(dir)
                && e.kind() != std::io::ErrorKind::DirectoryNotEmpty
            {
                return Err(e.into());
            }
        }
        let mut private: Private = load(&root.join("private.json"))?;
        if private.node.is_empty() {
            private.node = id();
            publish(&root.join("private.json"), &serde_json::to_vec(&private)?)?;
        }
        let ledger: Ledger = load(&root.join("ledger.json"))?;
        for (key, (_, t)) in &private.targets {
            t.validate()?;
            ensure!(*key == t.target_id, "服务端标识不一致，请恢复备份");
        }
        for (key, t) in &ledger.tunnels {
            t.mapping.validate()?;
            ensure!(
                *key == t.mapping.tunnel_id
                    && private
                        .targets
                        .get(&t.mapping.target_id)
                        .is_some_and(|(rev, _)| rev == &t.mapping.target_revision)
                    && !(t.deleting && t.enabled),
                "隧道绑定与配置不一致，请恢复同一批备份"
            );
        }
        let targets = private
            .targets
            .keys()
            .map(|k| {
                (
                    k.clone(),
                    Observation::new("unknown", "尚未验证或运行代次已更换", ""),
                )
            })
            .collect();
        let observations = ledger
            .tunnels
            .keys()
            .map(|k| (k.clone(), Observation::pending()))
            .collect();
        Ok(Some(Self {
            root: root.into(),
            _owner: owner,
            private,
            ledger,
            targets,
            observations,
        }))
    }
    pub fn node(&self) -> &str {
        &self.private.node
    }
    pub fn target(&self, key: &str) -> Result<&(String, Target)> {
        self.private
            .targets
            .get(key)
            .context("找不到服务端配置，请刷新列表")
    }
    pub fn group(&self, key: &str) -> Vec<Tunnel> {
        self.ledger
            .tunnels
            .values()
            .filter(|t| t.mapping.target_id == key)
            .cloned()
            .collect()
    }
    pub fn target_views(&self) -> Value {
        json!({"targets":self.private.targets.iter().map(|(key,(r,t))|t.view(r,&self.targets[key])).collect::<Vec<_>>()})
    }
    pub fn list(&self, target: Option<&str>, tunnel: Option<&str>) -> Value {
        let matches =
            |k: &str, t: &str| target.is_none_or(|a| a == k) && tunnel.is_none_or(|a| a == t);
        json!({"tunnels":self.ledger.tunnels.iter().filter(|(k,t)|matches(&t.mapping.target_id,k)).map(|(k,t)|t.view(&self.observations[k])).collect::<Vec<_>>(),
            "deleted":self.ledger.deleted.iter().filter(|(k,v)|tunnel.is_some() && matches(v["targetId"].as_str().unwrap_or_default(),k)).map(|(_,v)|v).collect::<Vec<_>>()})
    }
    pub fn save(&mut self, request: &str, t: Target) -> Result<Value> {
        t.validate()?;
        let key = t.target_id.clone();
        let fingerprint = hex::encode(Sha256::digest(serde_json::to_vec(&t)?));
        if let Some((prior, receipt)) = self.private.saves.get(request) {
            ensure!(
                prior == &fingerprint,
                "保存请求号已用于其他参数，请先核对原回执"
            );
            return Ok(receipt.clone());
        }
        ensure!(
            self.private.targets.get(&key).map(|(r, _)| r) == t.expected_revision.as_ref(),
            "服务端修订冲突，请先刷新"
        );
        ensure!(
            self.group(&key).is_empty(),
            "服务端已被隧道引用，请新建配置或先撤销关联隧道"
        );
        let rev = id();
        let obs = Observation::new("unknown", "已保存，尚未验证", "");
        let receipt = t.view(&rev, &obs);
        let mut next = self.private.clone();
        next.targets.insert(key.clone(), (rev, t));
        next.saves
            .insert(request.into(), (fingerprint, receipt.clone()));
        publish(&self.root.join("private.json"), &serde_json::to_vec(&next)?)?;
        self.private = next;
        self.targets.insert(key, obs);
        Ok(receipt)
    }
    pub fn key(&self, c: &Change) -> Result<String> {
        Ok(match c {
            Change::Create(m) => m.target_id.clone(),
            _ => self
                .ledger
                .tunnels
                .get(c.tunnel_id())
                .context("隧道不存在，请按原编号核对删除回执")?
                .mapping
                .target_id
                .clone(),
        })
    }
    fn commit(&mut self, next: Ledger) -> Result<()> {
        publish(&self.root.join("ledger.json"), &serde_json::to_vec(&next)?)?;
        self.ledger = next;
        Ok(())
    }
    pub fn change(&mut self, request: &str, c: Change) -> Result<()> {
        let key = c.tunnel_id().to_owned();
        let mut next = self.ledger.clone();
        match c {
            Change::Create(m) => {
                m.validate()?;
                ensure!(
                    self.target(&m.target_id)?.0 == m.target_revision,
                    "服务端修订已变化，请刷新后重新确认"
                );
                ensure!(
                    !next.tunnels.contains_key(&key) && !next.deleted.contains_key(&key),
                    "隧道编号已使用，请核对原记录"
                );
                next.tunnels.insert(
                    key.clone(),
                    Tunnel {
                        mapping: m,
                        enabled: true,
                        deleting: false,
                        revision: id(),
                        request_id: request.into(),
                    },
                );
            }
            Change::Switch(_, ref expected, _) | Change::Delete(_, ref expected) => {
                let row = next.tunnels.get_mut(&key).context("隧道不存在，请刷新")?;
                ensure!(
                    row.revision == *expected && !row.deleting,
                    "隧道修订已变化或正在删除，请先核对原回执"
                );
                row.enabled = matches!(c, Change::Switch(_, _, true));
                row.deleting = matches!(c, Change::Delete(..));
                row.revision = id();
                row.request_id = request.into();
            }
        }
        self.commit(next)?;
        self.observations.insert(key, Observation::pending());
        Ok(())
    }
    pub fn confirm(&mut self, key: &str, obs: Observation) -> Result<Value> {
        let row = self
            .ledger
            .tunnels
            .get(key)
            .context("隧道已移除，请核对原编号")?;
        if row.deleting && obs.state == "disabled" {
            let receipt = json!({"providerId":"frp","targetId":row.mapping.target_id,"tunnelId":key,"revision":row.revision,"requestId":row.request_id,"deleted":true,"localRevoked":true,"upstreamConfirmed":false,"observedAt":obs.observed_at,"generation":obs.generation});
            let mut next = self.ledger.clone();
            next.tunnels.remove(key);
            next.deleted.insert(key.into(), receipt.clone());
            self.commit(next)?;
            self.observations.remove(key);
            return Ok(receipt);
        }
        let v = row.view(&obs);
        self.observations.insert(key.into(), obs);
        Ok(v)
    }
}
