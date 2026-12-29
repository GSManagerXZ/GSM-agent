//! 预检和执行各自只占用一个持久任务。整批核对完成才开始发布；每个目标单独裁决。
use super::{TASK, check_binding, open, relative_path};
use crate::{
    archive::{self, Expansion, Format},
    management::{Manager, fs_error, join, response, submission_error},
    tree,
};
use gsm_file_access::{Access, DirectoryBinding, Entry, EntryKind, WriteMode};
use gsm_plugin_sdk::{Call, CallCode, CallError, Object, TaskContext};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{collections::HashSet, io};

const MAX_ITEMS: usize = 64;
const MAX_CONFLICTS: usize = 128;
const MAX_CONFLICT_BYTES: usize = 48 * 1024;

#[derive(Clone, Copy, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
enum Action {
    Copy,
    Move,
    Delete,
    Archive,
    Extract,
    Upload,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Item {
    path: String,
    target: Option<String>,
    kind: Option<EntryKind>,
    format: Option<Value>,
}

#[derive(Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
enum Choice {
    Replace,
    Skip,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Decision {
    #[serde(deserialize_with = "decode_index")]
    index: usize,
    path: String,
    revision: String,
    action: Choice,
}

// Protobuf Struct 的数字经由 double，拒绝小数、字符串以及越界索引。
fn decode_index<'de, D: serde::Deserializer<'de>>(d: D) -> Result<usize, D::Error> {
    let index = f64::deserialize(d)?;
    if (0.0..MAX_ITEMS as f64).contains(&index) && index.fract() == 0.0 {
        Ok(index as usize)
    } else {
        Err(serde::de::Error::custom("冲突索引必须是从零开始的批内整数"))
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Batch {
    scope: DirectoryBinding,
    action: Action,
    items: Vec<Item>,
    #[serde(default)]
    preview: bool,
    #[serde(default)]
    decisions: Vec<Decision>,
}

impl Batch {
    fn decode(mut input: Object) -> Result<Self, CallError> {
        input.remove("operation");
        let batch: Self = serde_json::from_value(Value::Object(input))
            .map_err(|e| CallError::invalid(format!("批量文件参数无效：{e}")))?;
        let action = batch.action;
        check_binding(&batch.scope)?;
        if !(1..=MAX_ITEMS).contains(&batch.items.len()) || batch.decisions.len() > MAX_CONFLICTS {
            return Err(CallError::invalid(
                "每批允许 1 至 64 项及最多 128 个冲突决策，请分批操作",
            ));
        }
        if (batch.preview && matches!(action, Action::Delete | Action::Archive))
            || (!batch.decisions.is_empty()
                && (batch.preview
                    || !matches!(action, Action::Copy | Action::Move | Action::Extract)))
        {
            return Err(CallError::invalid("该批量操作不接受预检或冲突决策"));
        }
        for item in &batch.items {
            relative_path(&item.path, false).map_err(fs_error)?;
            super::ordinary_path(&item.path).map_err(fs_error)?;
            if let Some(target) = &item.target {
                relative_path(target, action == Action::Extract).map_err(fs_error)?;
                super::ordinary_path(target).map_err(fs_error)?;
                if target == &item.path {
                    return Err(CallError::invalid("源和目标不能相同"));
                }
            }
            if item.target.is_some() == matches!(action, Action::Delete | Action::Upload)
                || (item.kind.is_some() && !matches!(action, Action::Delete | Action::Upload))
                || item.kind == Some(EntryKind::Other)
                || (action == Action::Upload
                    && (item.kind.is_none()
                        || (!batch.preview && item.kind != Some(EntryKind::Directory))))
                || (item.format.is_some() && !matches!(action, Action::Archive | Action::Extract))
            {
                return Err(CallError::invalid(
                    "批量动作与参数不符；上传执行仅能创建目录",
                ));
            }
            if matches!(action, Action::Archive | Action::Extract) {
                Format::select(
                    item.format.as_ref(),
                    (action == Action::Extract).then_some(&item.path),
                )?;
            }
        }
        let mut seen = HashSet::new();
        for d in &batch.decisions {
            relative_path(&d.path, false).map_err(fs_error)?;
            super::ordinary_path(&d.path).map_err(fs_error)?;
            let item = batch
                .items
                .get(d.index)
                .ok_or_else(|| CallError::invalid("冲突索引超出批次"))?;
            let target = item.target.as_deref().unwrap_or_default();
            if d.revision.is_empty()
                || d.revision.len() > 256
                || !seen.insert((d.index, &d.path))
                || !(d.path == target
                    || (action == Action::Extract
                        && (target.is_empty()
                            || d.path
                                .strip_prefix(target)
                                .is_some_and(|v| v.starts_with('/')))))
            {
                return Err(CallError::invalid("冲突决策重复、缺少版本或目标不属于该项"));
            }
        }
        Ok(batch)
    }

    fn bind(&self, access: &Access) -> Result<Access, CallError> {
        if !access
            .instance_batch_available(&self.scope.generation)
            .map_err(fs_error)?
        {
            return Err(CallError {
                code: CallCode::Unavailable,
                message: "执行器不支持批量文件操作，请同步更新文件插件及执行器后重试".into(),
            });
        }
        open(access, &self.scope).map_err(fs_error)
    }
}

#[derive(Serialize, Deserialize)]
struct Source {
    identity: String,
    revision: String,
}

type Revisions = Vec<Result<Source, String>>;

pub(super) async fn handle(
    manager: &Manager,
    call: Call,
    context: TaskContext,
) -> Result<Object, CallError> {
    let access = manager.access().clone();
    let mut input = call.input;
    if call.action == TASK {
        if !context.is_running_task() {
            return Err(CallError::invalid("请用 file.instance 提交持久文件任务"));
        }
        let revs: Revisions = input
            .remove("sourceRevisions")
            .and_then(|v| serde_json::from_value(v).ok())
            .ok_or_else(|| CallError::invalid("持久任务缺少批次来源"))?;
        let batch = Batch::decode(input)?;
        if revs.len()
            != if batch.action == Action::Upload {
                0
            } else {
                batch.items.len()
            }
        {
            return Err(CallError::invalid("批次来源与任务条目不匹配"));
        }
        let permit = manager.bridge_bulk().await?;
        return join(tokio::task::spawn_blocking(move || {
            let _permit = permit;
            let access = batch.bind(&access)?;
            Ok(batch.run(&access, &revs))
        }))
        .await;
    }
    let batch = Batch::decode(input.clone())?;
    // 与单项任务一样固定排队时的源；无法核实的项不得因排队期间出现同名对象而执行。
    let revisions: Revisions = manager
        .bridge_short(move || {
            let bound = batch.bind(&access)?;
            if batch.action == Action::Upload {
                return Ok(Vec::new());
            }
            Ok(batch
                .items
                .iter()
                .map(|item| {
                    bound
                        .stat(&item.path, &batch.scope.generation)
                        .map(|e| Source {
                            identity: e.identity,
                            revision: e.revision,
                        })
                        .map_err(|e| short_message(&fs_error(e).message))
                })
                .collect())
        })
        .await?;
    input.insert("sourceRevisions".into(), json!(revisions));
    let snapshot = context
        .tasks
        .submit(TASK, call.request_id, input)
        .await
        .map_err(submission_error)?;
    Ok(response(json!({"taskId": snapshot.task_id})))
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Conflict {
    index: usize,
    path: String,
    revision: String,
    can_replace: bool,
}

#[derive(Default)]
struct Scan {
    conflicts: Vec<Conflict>,
    bytes: u64,
    remaining: usize,
}

impl Scan {
    fn conflict(
        &mut self,
        index: usize,
        path: &str,
        entry: Entry,
        file: bool,
    ) -> Result<(), CallError> {
        if entry.revision.is_empty() || entry.revision.len() > 256 {
            return Err(CallError::invalid("目标缺少可核实版本"));
        }
        self.conflicts.push(Conflict {
            index,
            path: path.into(),
            revision: entry.revision,
            can_replace: file && entry.kind == EntryKind::File,
        });
        if self.conflicts.len() > MAX_CONFLICTS {
            return Err(tree::budget("冲突超限"));
        }
        Ok(())
    }
}

struct Plan {
    source: Option<Entry>,
    expansion: Option<Expansion>,
    // 只计划缺失的外层子树或已有目录下的文件，跳过阻挡目录同时排除后代。
    outputs: Vec<(String, String)>,
}

fn existing(access: &Access, generation: &str, path: &str) -> Result<Option<Entry>, CallError> {
    match access.stat(path, generation) {
        Ok(entry) if entry.kind == EntryKind::Other => {
            Err(CallError::invalid("不访问链接、重解析点或特殊文件"))
        }
        Ok(entry) => Ok(Some(entry)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(fs_error(e)),
    }
}

impl Batch {
    fn scan(
        &self,
        access: &Access,
        index: usize,
        revs: &Revisions,
        scan: &mut Scan,
    ) -> Result<Plan, CallError> {
        let item = &self.items[index];
        let generation = &self.scope.generation;
        let mut plan = Plan {
            source: None,
            expansion: None,
            outputs: Vec::new(),
        };
        if self.action == Action::Upload {
            // 不存在的父目录可另行创建；非目录祖先阻挡整个分支，绝不能将其当成待替换文件。
            for (end, _) in item
                .path
                .match_indices('/')
                .chain(std::iter::once((item.path.len(), "")))
            {
                let path = &item.path[..end];
                let Some(found) = existing(access, generation, path)? else {
                    break;
                };
                let file = path == item.path && item.kind == Some(EntryKind::File);
                if file || found.kind != EntryKind::Directory {
                    scan.conflict(index, path, found, file)?;
                    break;
                }
            }
            return Ok(plan);
        }
        let queued = revs[index]
            .as_ref()
            .map_err(|e| CallError::invalid(format!("未能核实排队时的源：{e}")))?;
        let source = access.stat(&item.path, generation).map_err(fs_error)?;
        if queued.revision.is_empty()
            || source.revision != queued.revision
            || source.identity != queued.identity
            || item.kind.is_some_and(|kind| kind != source.kind)
            || source.kind == EntryKind::Other
        {
            return Err(CallError::invalid("源对象已变化，请重新选择后操作"));
        }
        let target = item.target.as_deref().unwrap_or_default();
        match self.action {
            Action::Copy | Action::Move => {
                if let Some(found) = existing(access, generation, target)? {
                    if found.identity == source.identity {
                        return Err(CallError::invalid("源和目标不能为同一对象"));
                    }
                    scan.conflict(index, target, found, source.kind == EntryKind::File)?;
                }
            }
            Action::Extract => {
                let expansion = Expansion::decode(
                    access,
                    generation,
                    &item.path,
                    &queued.revision,
                    Format::select(item.format.as_ref(), Some(&item.path))?,
                    self.preview,
                    (&mut scan.bytes, &mut scan.remaining),
                )?;
                let mut merged = HashSet::new();
                for (name, dir) in expansion.entries() {
                    let path = if name.is_empty() {
                        target.to_owned()
                    } else {
                        tree::join(access, target, name)
                    };
                    relative_path(&path, true).map_err(fs_error)?;
                    super::ordinary_path(&path).map_err(fs_error)?;
                    if self.items.iter().any(|it| it.path == path) {
                        return Err(CallError::invalid("不能解压到本批源压缩包自身"));
                    }
                    if !name.is_empty()
                        && !merged.contains(name.rsplit_once('/').map_or("", |(parent, _)| parent))
                    {
                        continue;
                    }
                    match existing(access, generation, &path)? {
                        Some(e) if revs.iter().flatten().any(|s| s.identity == e.identity) => {
                            return Err(CallError::invalid(
                                "不能用归档内容替换本批源压缩包或其别名",
                            ));
                        }
                        Some(e) if dir && e.kind == EntryKind::Directory => {
                            merged.insert(name);
                            continue;
                        }
                        Some(e) => scan.conflict(index, &path, e, !dir)?,
                        None => (),
                    }
                    plan.outputs.push((name.to_owned(), path));
                }
                plan.expansion = Some(expansion);
            }
            _ => (),
        }
        plan.source = Some(source);
        Ok(plan)
    }

    fn run(&self, access: &Access, revs: &Revisions) -> Object {
        let mut scan = Scan {
            remaining: tree::MAX_ITEMS,
            ..Scan::default()
        };
        let mut plans = Vec::new();
        for index in 0..self.items.len() {
            let start = scan.conflicts.len();
            let plan = self.scan(access, index, revs, &mut scan);
            if scan.conflicts.len() > MAX_CONFLICTS
                || serde_json::to_vec(&scan.conflicts).unwrap().len() > MAX_CONFLICT_BYTES
            {
                let results = (0..self.items.len())
                    .map(|i| row(i, "failed", "冲突超限：本批未写入，请拆分后重新预检"))
                    .collect::<Vec<_>>();
                return response(json!({"results":results,"conflicts":[]}));
            }
            if plan.is_err() {
                scan.conflicts.truncate(start);
            }
            plans.push((index, plan));
        }
        if self.action == Action::Upload && !self.preview {
            plans.sort_by_key(|(index, _)| self.items[*index].path.matches('/').count());
        }
        let mut results = Vec::new();
        for (index, plan) in plans {
            let result = match plan {
                Err(error) => Err(error),
                Ok(_) if self.preview => continue,
                Ok(plan) => self.apply(access, index, plan, &scan.conflicts),
            };
            results.push(match result {
                Ok(value) => value,
                Err(e) if matches!(e.code, CallCode::OutcomeUnknown) => {
                    row(index, "needsReview", &format!("结果待核查：{}", e.message))
                }
                Err(e) => {
                    let message = if ["源对象已变化", "目标冲突", "目标已变化", "不支持替换"]
                        .iter()
                        .any(|prefix| e.message.starts_with(prefix))
                    {
                        e.message
                    } else {
                        format!("文件操作失败：{}", e.message)
                    };
                    row(index, "failed", &message)
                }
            });
        }
        results.sort_by_key(|v| v["index"].as_u64());
        let conflicts: Vec<_> = scan
            .conflicts
            .into_iter()
            .filter(|c| self.preview || results[c.index]["status"] == "failed")
            .collect();
        response(json!({"results":results, "conflicts":conflicts}))
    }

    fn apply(
        &self,
        access: &Access,
        index: usize,
        plan: Plan,
        conflicts: &[Conflict],
    ) -> Result<Value, CallError> {
        let item = &self.items[index];
        let generation = &self.scope.generation;
        let decisions = self
            .decisions
            .iter()
            .filter(|d| d.index == index)
            .collect::<Vec<_>>();
        let choice = |path: &str| decisions.iter().copied().find(|d| d.path == path);
        let mut matched = 0;
        for conflict in conflicts.iter().filter(|c| c.index == index) {
            let Some(d) = choice(&conflict.path) else {
                return Err(CallError::invalid(
                    "目标冲突：尚未确认，未写入此项，请重新预检",
                ));
            };
            if d.revision != conflict.revision
                || existing(access, generation, &d.path)?.is_none_or(|e| e.revision != d.revision)
            {
                return Err(CallError::invalid("目标已变化，请重新预检"));
            }
            if d.action == Choice::Replace && !conflict.can_replace {
                return Err(CallError::invalid("不支持替换：同名目录或不同类型只能跳过"));
            }
            matched += 1;
        }
        if matched != decisions.len() {
            return Err(CallError::invalid("目标已变化：旧冲突不再匹配，请重新预检"));
        }
        let completed = || row(index, "completed", "");
        let skipped = || row(index, "skipped", "");
        if self.action == Action::Upload {
            match existing(access, generation, &item.path)? {
                Some(e) if e.kind == EntryKind::Directory => (),
                Some(_) => return Err(CallError::invalid("目标冲突：目录被其他类型阻挡")),
                None => access.mkdir(&item.path, generation).map_err(fs_error)?,
            }
            return Ok(completed());
        }
        let source = plan.source.unwrap();
        if access
            .stat(&item.path, generation)
            .map_err(fs_error)?
            .revision
            != source.revision
        {
            return Err(CallError::invalid("源对象已变化，请重新选择后操作"));
        }
        let target = item.target.as_deref().unwrap_or_default();
        let mode = |path: &str| {
            choice(path).map_or(WriteMode::CreateNew, |d| {
                WriteMode::IfRevision(d.revision.clone())
            })
        };
        if let Some(mut expansion) = plan.expansion {
            let mut count = 0;
            let mut skips = 0;
            for (name, path) in plan.outputs {
                if choice(&path).is_some_and(|d| d.action == Choice::Skip) {
                    skips += 1;
                    continue;
                }
                if let Err(error) = expansion.publish(access, generation, &path, &name, mode(&path))
                {
                    if count == 0 {
                        return Err(error);
                    }
                    return Ok(row(
                        index,
                        "needsReview",
                        &format!(
                            "可能部分完成：已发布 {count} 项，停止于 {path:?}：{}",
                            error.message
                        ),
                    ));
                }
                count += 1;
            }
            return Ok(match (count, skips) {
                (_, 0) => completed(),
                (0, _) => skipped(),
                _ => row(
                    index,
                    "completed",
                    &format!("解压部分跳过：跳过 {skips} 项，发布 {count} 项"),
                ),
            });
        }
        if choice(target).is_some_and(|d| d.action == Choice::Skip) {
            return Ok(skipped());
        }
        match self.action {
            Action::Move => {
                if source.kind == EntryKind::Directory {
                    tree::snapshot(access, generation, &item.path, false)?;
                }
                access
                    .instance_move(
                        &item.path,
                        target,
                        generation,
                        &source.revision,
                        choice(target).map(|d| d.revision.as_str()),
                    )
                    .map_err(fs_error)?;
            }
            Action::Copy if source.kind == EntryKind::File => {
                let node = tree::Node {
                    entry: source,
                    path: item.path.clone(),
                    relative: String::new(),
                };
                tree::copy_file(access, generation, &node, target, mode(target), &|| Ok(()))?;
            }
            Action::Copy => {
                tree::copy(access, generation, &item.path, target)?;
            }
            Action::Archive => {
                archive::create(
                    access,
                    generation,
                    &item.path,
                    target,
                    Format::select(item.format.as_ref(), None)?,
                )?;
            }
            Action::Delete if source.kind == EntryKind::Directory => {
                if let Err(e) = tree::remove(access, generation, &item.path, &source.identity) {
                    return Ok(row(
                        index,
                        "needsReview",
                        &format!("可能部分完成：{}", e.message),
                    ));
                }
            }
            Action::Delete => access
                .delete_if(&item.path, generation, false, &source.identity)
                .map_err(fs_error)?,
            Action::Extract | Action::Upload => unreachable!(),
        }
        Ok(completed())
    }
}

fn short_message(message: &str) -> String {
    let mut text = String::new();
    let mut bytes = 0;
    for c in message.chars().filter(|c| !c.is_control()) {
        bytes += c.len_utf8() + usize::from(matches!(c, '"' | '\\'));
        if bytes > 128 {
            break;
        }
        text.push(c);
    }
    text
}

fn row(index: usize, status: &str, message: &str) -> Value {
    let mut result = json!({"index":index,"status":status});
    if !message.is_empty() {
        result["message"] = json!(short_message(message));
    }
    result
}
