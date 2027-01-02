//! 文件插件独占发布与计量，独立的索引不接触宿主任务库。运行插件只读门禁。
mod publish;
pub(crate) use publish::SaveTransaction;
mod scan;
#[cfg(test)]
mod tests;

use crate::{
    instance,
    management::{Manager, action, fs_error, join, response, submission_error, unavailable},
};
use anyhow::{Context, Result, ensure};
use gsm_file_access::{Access, DirectoryBinding, MetadataCursor};
use gsm_plugin_sdk::{Action, Call, CallError, Hooks, Object, PluginConfig, TaskContext};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    fs,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard},
};
use uuid::Uuid;

const CAPS: &str = "file.storageQuota.capabilities";
const CONFIGURE: &str = "file.storageQuota.configure";
const STATUS: &str = "file.storageQuota.status";
const SUBMIT: &str = "file.storageQuota.scan.submit";
pub const TASK: &str = "file.storageQuota.scan";
const FORMAT: i64 = 2;

// 保留临时条目的元数据以便按原事务的目录移动计量。仅匹配受管库根与规范编号，
// 不排除普通游戏目录中的同名目录、非编号路径或任何正式 items 目录。
fn temporary(path: &str) -> bool {
    let mut parts = path.split('/');
    let canonical = |part: Option<&str>| {
        part.is_some_and(|s| Uuid::parse_str(s).is_ok_and(|id| id.to_string() == s))
    };
    let reserved = match parts.next() {
        Some(crate::saves::ROOT) => matches!(parts.next(), Some("txn" | "trash" | "exports")),
        Some(crate::saves::BACKUPS) => {
            canonical(parts.next()) && matches!(parts.next(), Some("txn" | "trash"))
        }
        _ => false,
    };
    reserved && canonical(parts.next())
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields, default)]
struct Config {
    storage_quota_enabled: bool,
    running_scan_interval_minutes: u16,
}
impl Default for Config {
    fn default() -> Self {
        Self {
            storage_quota_enabled: false,
            running_scan_interval_minutes: 60,
        }
    }
}
impl Config {
    fn validate(&self) -> Result<()> {
        ensure!(
            (1..=1440).contains(&self.running_scan_interval_minutes),
            "运行中校核间隔须为 1 到 1440 分钟"
        );
        Ok(())
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Target {
    provider: String,
    instance_id: Uuid,
    scope: DirectoryBinding,
}
impl Target {
    fn key(&self) -> String {
        format!("{}:{}", self.provider, self.instance_id)
    }
}

fn number(value: Option<Value>) -> Result<i64, CallError> {
    value
        .and_then(|v| {
            v.as_str().and_then(|s| {
                s.parse::<i64>()
                    .ok()
                    .filter(|n| *n > 0 && n.to_string() == s)
            })
        })
        .ok_or_else(|| CallError::invalid("配额字节和修订须为正整数十进制字符串"))
}

struct Request {
    target: Target,
    rev: i64,
    quota: Option<i64>,
}
impl Request {
    fn parse(action: &str, mut input: Object) -> Result<Self, CallError> {
        let rev = if action == STATUS {
            0
        } else {
            number(input.remove("revision"))?
        };
        let quota = if action == CONFIGURE {
            match input.remove("quotaBytes") {
                Some(Value::Null) => None,
                value => Some(number(value)?),
            }
        } else {
            None
        };
        let target: Target = serde_json::from_value(Value::Object(input))
            .map_err(|e| CallError::invalid(format!("磁盘统计目标无效：{e}")))?;
        if target.instance_id.is_nil()
            || target.provider.trim().is_empty()
            || target.provider.len() > 256
        {
            return Err(CallError::invalid("磁盘统计需要有效的运行插件和实例编号"));
        }
        instance::check_binding(&target.scope)?;
        Ok(Self { target, rev, quota })
    }
}

pub struct Quota {
    root: PathBuf,
    index: Mutex<Index>,
}
struct Index {
    db: Connection,
    cursors: HashMap<String, MetadataCursor>,
}
struct Policy {
    id: String,
    scope: DirectoryBinding,
    rev: i64,
    quota: Option<i64>,
    used: Option<i64>,
    sampled: Option<String>,
    dirty: bool,
    base: String,
    scan: Option<String>,
    pending: Option<String>,
}
impl Policy {
    fn locked(&self) -> bool {
        self.quota.is_some() && (self.dirty || self.used.is_none() || self.used > self.quota)
    }
    fn read(db: &Connection, key: &str) -> Result<Option<Self>> {
        let row = db.query_row("SELECT scope,rev,quota,used,sampled,dirty,base,scan,pending FROM policies WHERE id=?", [key], |r| {
            Ok((r.get::<_,String>(0)?,r.get(1)?,r.get(2)?,r.get(3)?,r.get(4)?,r.get(5)?,r.get(6)?,r.get(7)?,r.get(8)?))
        }).optional()?;
        let Some((scope, rev, quota, used, sampled, dirty, base, scan, pending)) = row else {
            return Ok(None);
        };
        Ok(Some(Self {
            id: key.into(),
            scope: serde_json::from_str(&scope)?,
            rev,
            quota,
            used,
            sampled,
            dirty,
            base,
            scan,
            pending,
        }))
    }
}

impl Quota {
    pub fn open(state: &Path) -> Result<Arc<Self>> {
        let root = state.join("file-manager").join("storage-quota");
        fs::create_dir_all(&root)?;
        let path = root.join("index.sqlite");
        ensure!(
            path.try_exists()? || fs::read_dir(&root)?.next().is_none(),
            "原磁盘配额索引缺失，不能以空记录覆盖；请检查节点状态目录后重试"
        );
        let db = Connection::open(path)?;
        db.execute_batch(include_str!("quota/index.sql"))?;
        Ok(Arc::new(Self {
            root,
            index: Mutex::new(Index {
                db,
                cursors: HashMap::new(),
            }),
        }))
    }
    fn lock(&self) -> Result<MutexGuard<'_, Index>> {
        self.index
            .lock()
            .map_err(|_| anyhow::anyhow!("磁盘计量锁不可用，请检查插件后重新核对"))
    }
    pub fn hooks(self: &Arc<Self>, hooks: Hooks) -> Hooks {
        let config = PluginConfig::new(Config::default());
        let initial = config.clone();
        let start = self.clone();
        let reload = self.clone();
        hooks
            .on_start(move || async move { start.lock()?.configure(&initial.current(), true) })
            .with_config_reload(config, Config::validate, move |_, new| {
                let quota = reload.clone();
                async move {
                    quota
                        .index
                        .try_lock()
                        .map_err(|_| anyhow::anyhow!("正在发布文件或统计，请稍后重试配置"))?
                        .configure(&new, false)
                }
            })
    }
    pub async fn handle(
        self: Arc<Self>,
        manager: &Manager,
        call: Call,
        context: TaskContext,
    ) -> Result<Object, CallError> {
        let access = manager.access().clone();
        let node = manager.node();
        if call.action == CAPS {
            if !call.input.is_empty() {
                return Err(CallError::invalid("磁盘统计能力查询不接受参数"));
            }
            return manager.bridge_short(move || {
                let generation=access.generation().map_err(fs_error)?;
                let supported=access.metadata_available(&generation).map_err(fs_error)?;
                let (enabled,minutes)=self.lock().and_then(|i|i.settings()).map_err(failure)?;
                Ok(response(json!({"nodeId":node,"generation":generation,"version":u8::from(supported),"storageQuotaEnabled":enabled,"runningScanIntervalMinutes":minutes})))
            }).await;
        }
        let req = Request::parse(&call.action, call.input.clone())?;
        match call.action.as_str() {
            SUBMIT => {
                // 宿主按插件、动作、原请求号及完整输入去重；不要往输入里加入随机游标。
                let task = context
                    .tasks
                    .submit(TASK, call.request_id, call.input)
                    .await
                    .map_err(submission_error)?;
                Ok(response(json!({"taskId":task.task_id})))
            }
            TASK if context.is_running_task() => {
                let permit = manager.bridge_bulk().await?;
                join(tokio::task::spawn_blocking(move || {
                    let _permit = permit;
                    self.scan(&access, &req, &context)
                }))
                .await
            }
            STATUS | CONFIGURE => {
                manager
                    .bridge_short(move || self.sync(&access, &req, call.action == CONFIGURE))
                    .await
            }
            _ => Err(CallError::unknown_action()),
        }
    }
    fn sync(&self, access: &Access, req: &Request, configure: bool) -> Result<Object, CallError> {
        let target = &req.target;
        let key = target.key();
        let mut index = self.lock().map_err(failure)?;
        let old = Policy::read(&index.db, &key).map_err(failure)?;
        let same = old.as_ref().is_some_and(|p| p.scope == target.scope);
        if configure
            && let Some(p) = &old
            && (p.rev > req.rev || (p.rev == req.rev && (!same || req.quota != p.quota)))
        {
            return Err(CallError::invalid(
                "磁盘配额修订过期或同修订参数冲突，请先查询已同步的策略",
            ));
        }
        // 删除实例时原目录可能已不再授权；仅撤销原身份的限额，不打开旧目录。
        let clear = configure && req.quota.is_none() && same;
        if !clear {
            let bound = instance::open(access, &target.scope).map_err(fs_error)?;
            if let Some(p) = &old
                && same
                && p.pending.is_some()
            {
                index.reconcile(&bound, p).map_err(failure)?;
            }
        }
        if configure && old.as_ref().is_none_or(|p| p.rev != req.rev) {
            if !clear
                && (!index.settings().map_err(failure)?.0
                    || !access
                        .metadata_available(&target.scope.generation)
                        .map_err(fs_error)?)
            {
                return Err(unavailable(
                    "磁盘统计已关闭或执行器不支持，请核对配置与文件组件",
                ));
            }
            if req.quota.is_some() {
                let marker = self.root.join(hex::encode(Sha256::digest(key.as_bytes())));
                fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(marker)
                    .and_then(|f| f.sync_all())
                    .map_err(fs_error)?;
            }
            index.save(req, old.as_ref()).map_err(failure)?;
        }
        index.status(target).map_err(failure)
    }
}

fn failure(error: anyhow::Error) -> CallError {
    unavailable(&format!(
        "磁盘计量失败：{error:#}；请核对目录及原任务后重试"
    ))
}

impl Index {
    fn settings(&self) -> Result<(bool, u16)> {
        Ok(self
            .db
            .query_row("SELECT enabled,minutes FROM settings", [], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })?)
    }
    fn configure(&mut self, config: &Config, startup: bool) -> Result<()> {
        config.validate()?;
        let tx = self.db.transaction()?;
        let reset: bool = tx.query_row(
            "SELECT enabled<>?1 OR format<>?2 FROM settings",
            params![config.storage_quota_enabled, FORMAT],
            |r| r.get(0),
        )?;
        if startup || reset {
            tx.execute_batch(
                "INSERT OR IGNORE INTO retired SELECT scan FROM policies WHERE scan IS NOT NULL;
                UPDATE policies SET scan=NULL,subtotal=0 WHERE scan IS NOT NULL;",
            )?;
        }
        if reset {
            tx.execute(
                "UPDATE policies SET used=NULL,sampled=NULL,dirty=1,pending=NULL",
                [],
            )?;
        }
        tx.execute(
            "UPDATE settings SET enabled=?1,minutes=?2,format=?3",
            params![
                config.storage_quota_enabled,
                config.running_scan_interval_minutes,
                FORMAT
            ],
        )?;
        tx.commit()?;
        if startup || reset {
            self.cursors.clear();
        }
        Ok(())
    }
    fn save(&mut self, req: &Request, old: Option<&Policy>) -> Result<()> {
        let key = req.target.key();
        let tx = self.db.transaction()?;
        if let Some(p) = old
            && let Some(scan) = &p.scan
        {
            tx.execute("INSERT OR IGNORE INTO retired VALUES(?)", [scan])?;
        }
        if old.is_some_and(|p| p.scope == req.target.scope) {
            tx.execute(
                "UPDATE policies SET rev=?2,quota=?3,scan=NULL,subtotal=0 WHERE id=?1",
                params![key, req.rev, req.quota],
            )?;
        } else {
            if let Some(p) = old {
                tx.execute("INSERT OR IGNORE INTO retired VALUES(?)", [&p.base])?;
            }
            tx.execute(
                "INSERT OR REPLACE INTO policies(id,scope,rev,quota,base) VALUES(?,?,?,?,?)",
                params![
                    key,
                    serde_json::to_string(&req.target.scope)?,
                    req.rev,
                    req.quota,
                    Uuid::new_v4().to_string()
                ],
            )?;
        }
        tx.commit()?;
        self.cursors.remove(&key);
        Ok(())
    }
    fn status(&self, t: &Target) -> Result<Object> {
        let mut out = json!({"provider":t.provider,"instanceId":t.instance_id,"scope":t.scope,"revision":"0","quotaBytes":null,"locked":false,"reason":"","scanStatus":"unknown","scanPending":false});
        if let Some(p) = Policy::read(&self.db, &t.key())? {
            let enabled = self.settings()?.0;
            let same = p.scope == t.scope;
            out["scope"] = json!(p.scope);
            out["revision"] = json!(p.rev.to_string());
            out["quotaBytes"] = json!(p.quota.map(|n| n.to_string()));
            out["scanPending"] = json!(enabled && same && p.scan.is_some());
            if same
                && enabled
                && let Some(used) = p.used
            {
                out["scanStatus"] = json!(if p.dirty { "stale" } else { "ready" });
                out["usedBytes"] = json!(used.to_string());
                out["sampledAt"] = json!(p.sampled);
            }
            if enabled && p.quota.is_some() && (!same || p.locked()) {
                out["locked"] = json!(true);
                out["reason"] = json!(if !same || p.dirty || p.used.is_none() {
                    "磁盘用量尚未核实，请等待统计完成"
                } else {
                    "磁盘用量超限，请清理文件或提高限额"
                });
            }
        }
        Ok(response(out))
    }
}

pub fn actions() -> Vec<Action> {
    let output = json!({"scope":{"type":"object"},"provider":{"type":"string"},"instanceId":{"type":"string"},"revision":{"type":"string"},"quotaBytes":{"type":["string","null"]},"usedBytes":{"type":"string"},"sampledAt":{"type":"string"},"locked":{"type":"boolean"},"reason":{"type":"string"},"scanPending":{"type":"boolean"},"scanStatus":{"enum":["unknown","stale","ready"]}});
    let mut list = vec![action(
        CAPS,
        &[],
        &[],
        json!({"version":{"type":"integer"},"nodeId":{"type":"string"},"generation":{"type":"string"},"storageQuotaEnabled":{"type":"boolean"},"runningScanIntervalMinutes":{"type":"integer"}}),
    )];
    for name in [STATUS, CONFIGURE, SUBMIT, TASK] {
        let mut fields = vec![
            ("scope", "object"),
            ("provider", "string"),
            ("instanceId", "string"),
        ];
        if name != STATUS {
            fields.push(("revision", "string"));
        }
        if name == CONFIGURE {
            fields.push(("quotaBytes", "string"));
        }
        let mut a = action(
            name,
            &fields,
            &fields.iter().map(|v| v.0).collect::<Vec<_>>(),
            if name == SUBMIT {
                json!({"taskId":{"type":"string"}})
            } else {
                output.clone()
            },
        );
        if name == CONFIGURE {
            a.input_schema["properties"]["quotaBytes"]["type"] = json!(["string", "null"]);
        }
        list.push(a);
    }
    list
}
