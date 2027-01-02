//! `file.cloneDirectory`：把实例/游戏目录原子克隆为全新目录的持久任务。
//! 提交入口完成全部参数校验与授权代次绑定；执行入口驱动 file-access
//! 的分批扫描/复制/发布，在推进之间回报进度并响应协作取消。
pub mod remote;
use crate::{
    directory,
    management::{
        Manager, fs_error, required, response, submission_error, unavailable, valid_path,
    },
};
use gsm_file_access::{
    Access, ClonePhase, CloneProgress, CloneRequest, CloneStep, DirectoryBinding, DirectoryProof,
};
use gsm_plugin_sdk::{Action, Call, CallCode, CallError, Object, TaskContext, TaskProgress};
use serde::Deserialize;
use serde_json::{Value, json};
use std::time::{Duration, Instant};
use tokio::task::spawn_blocking;
use uuid::Uuid;

pub(crate) const SUBMIT: &str = "file.cloneDirectory.submit";
pub const TASK: &str = "file.cloneDirectory";

/// 每次推进的扫描页数与复制字节预算；取消检查粒度约 1 MiB。
const SCAN_PAGES: usize = 8;
const COPY_BYTES: u64 = 1024 * 1024;
const REPORT_INTERVAL: Duration = Duration::from_millis(250);
const REPORT_ENTRIES: u64 = 64;
const REPORT_BYTES: u64 = 16 * 1024 * 1024;

#[derive(Deserialize, Clone)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct CloneInput {
    node_id: Uuid,
    source: String,
    #[serde(default)]
    source_view: directory::View,
    target: String,
    #[serde(default)]
    target_view: directory::View,
    #[serde(default)]
    generation: String,
    #[serde(default)]
    expected_source_proof: Option<DirectoryProof>,
    #[serde(default)]
    exclude_top_level: Vec<String>,
}

impl CloneInput {
    fn parse(node: Uuid, input: &Object) -> Result<Self, CallError> {
        let mut req: Self = serde_json::from_value(Value::Object(input.clone()))
            .map_err(|error| CallError::invalid(format!("克隆参数无效：{error}")))?;
        if req.node_id != node {
            return Err(CallError::invalid("nodeId 必须等于当前节点 ID"));
        }
        valid_path(&req.source)?;
        valid_path(&req.target)?;
        if req.source == req.target {
            return Err(CallError::invalid("源目录与目标目录不能相同"));
        }
        if req.generation.len() > 128 {
            return Err(CallError::invalid("generation 缺失或格式不正确"));
        }
        // NIT 2：birth 与 DirectoryBinding.proof 的输出对称，允许无创建时间的
        // 文件系统传 null；仅在 Some 时校验非空且不超过 128 字节。
        if let Some(proof) = &req.expected_source_proof
            && (proof.identity.is_empty()
                || proof.identity.len() > 256
                || proof
                    .birth
                    .as_ref()
                    .is_some_and(|birth: &String| birth.is_empty() || birth.len() > 128))
        {
            return Err(CallError::invalid(
                "expectedSourceProof 缺少有效的目录身份或创建时间",
            ));
        }
        req.exclude_top_level = validate_excludes(&req.exclude_top_level)?;
        Ok(req)
    }
}

/// 顶层排除名单：非空单段文件名，禁止分隔符与点段，最多 16 项并去重。
fn validate_excludes(names: &[String]) -> Result<Vec<String>, CallError> {
    if names.len() > 16 {
        return Err(CallError::invalid("顶层排除名单最多 16 项"));
    }
    let mut unique = std::collections::BTreeSet::new();
    for name in names {
        let bytes = name.as_bytes();
        if name.is_empty()
            || bytes.len() > 255
            || bytes.contains(&b'/')
            || bytes.contains(&b'\\')
            || bytes.contains(&0)
            || name == "."
            || name == ".."
        {
            return Err(CallError::invalid(format!(
                "顶层排除项必须是非空单段文件名：{name:?}"
            )));
        }
        unique.insert(name.clone());
    }
    // 即使旧面板没有传排除参数，也不能把原实例受管备份复制到新实例。
    unique.insert(crate::saves::BACKUPS.to_owned());
    if unique.len() > 16 {
        return Err(CallError::invalid(
            "含通用备份库在内最多可排除 16 个顶层名称，请减少排除项后重试",
        ));
    }
    Ok(unique.into_iter().collect())
}

pub(crate) async fn handle(
    manager: &Manager,
    call: Call,
    context: TaskContext,
) -> Result<Object, CallError> {
    let access = manager.access().clone();
    if call.action == SUBMIT {
        let req = CloneInput::parse(manager.node(), &call.input)?;
        let generation = manager
            .bridge_short(move || {
                let current = access.generation().map_err(fs_error)?;
                if !req.generation.is_empty() && req.generation != current {
                    return Err(CallError::invalid(
                        "generation 与当前文件授权代次不一致，请重新提交",
                    ));
                }
                Ok(if req.generation.is_empty() {
                    current
                } else {
                    req.generation
                })
            })
            .await?;
        let mut input = call.input;
        input.insert("generation".into(), json!(generation));
        let snapshot = context
            .tasks
            .submit(TASK, call.request_id, input)
            .await
            .map_err(submission_error)?;
        return Ok(response(json!({"taskId": snapshot.task_id})));
    }
    if !context.is_running_task() {
        return Err(CallError::invalid(
            "请用 file.cloneDirectory.submit 提交持久克隆任务",
        ));
    }
    let req = CloneInput::parse(manager.node(), &call.input)?;
    let generation = required(&call.input, "generation", 128)?.to_owned();
    if context.is_cancellation_requested() {
        return Err(context.complete_cancelled());
    }
    let permit = manager.clone_permit().await?;
    let _permit = permit;
    let task_id = context.task_id.clone().ok_or_else(|| CallError {
        code: CallCode::Internal,
        message: "克隆任务缺少宿主任务 ID".into(),
    })?;
    let binding_access = access.clone();
    let prep_req = req.clone();
    let prep_generation = generation.clone();
    let prep = match spawn_blocking(move || prepare(&access, &prep_req, &prep_generation)).await {
        Ok(result) => result?,
        Err(_) => return Err(unknown_stop()),
    };
    execute(
        &context,
        &task_id,
        req,
        prep,
        generation.clone(),
        binding_access,
    )
    .await
}

struct Prepared {
    source: DirectoryBinding,
    target_view: String,
    stage: gsm_file_access::CloneStage,
}

/// 组装执行器克隆请求。无论调用方是否显式提供 expectedSourceProof，
/// 始终把已绑定核实的源证明传给执行器（B2：bind 与 begin 之间源目录
/// 被掉包时，CloneBegin 直接拒绝）。
fn clone_request<'a>(
    req: &'a CloneInput,
    source: &'a DirectoryBinding,
    target_view: &'a str,
    generation: &'a str,
) -> CloneRequest<'a> {
    CloneRequest {
        source: &source.file_path,
        target: target_view,
        generation,
        expected_source: Some(&source.proof),
        exclude_top_level: &req.exclude_top_level,
    }
}

/// 把宿主视图目标路径换算为授权视图内的绝对路径：父目录绑定回读得到
/// 的 file_path 按平台用 `Path::join` 拼接末段（B1：不手工硬拼 `/`，
/// Windows verbatim 路径的末段解析也保持正确）。
fn target_file_view(parent_view: &str, name: &str) -> Result<String, CallError> {
    std::path::Path::new(parent_view)
        .join(name)
        .to_str()
        .map(str::to_owned)
        .ok_or_else(|| CallError::invalid("目标文件视图路径不是有效 UTF-8"))
}

fn prepare(access: &Access, req: &CloneInput, generation: &str) -> Result<Prepared, CallError> {
    let scoped = access.recursive();
    if scoped.generation().map_err(fs_error)? != generation {
        return Err(unavailable("文件管理授权代次已变更；未执行旧任务"));
    }
    if !scoped.clone_version(generation).map_err(fs_error)? {
        return Err(unavailable(
            "现有文件执行器不支持目录克隆，请更新节点文件组件",
        ));
    }
    let host_view = matches!(req.source_view, directory::View::Host);
    let source = scoped
        .bind_directory(&req.source, generation, false, host_view)
        .map_err(fs_error)?;
    if let Some(expected) = &req.expected_source_proof
        && source.proof != *expected
    {
        return Err(CallError::invalid("源目录证明与提交时不一致，未执行克隆"));
    }
    let target_view = if matches!(req.target_view, directory::View::Host) {
        let target = std::path::Path::new(req.target.as_str());
        let name = target
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(|| CallError::invalid("目标路径没有可用的末段名称"))?;
        let parent = target
            .parent()
            .and_then(|parent| parent.to_str())
            .ok_or_else(|| CallError::invalid("目标目录没有父路径"))?;
        let parent_view = scoped
            .bind_directory(parent, generation, false, true)
            .map_err(fs_error)?
            .file_path;
        target_file_view(&parent_view, name)?
    } else {
        req.target.clone()
    };
    // 目标视图此时已是授权视图内的 file_path；发布成功后的绑定回读固定
    // 按 file 视图执行，绝不对已转换的路径再次剥离授权根（B1）。
    let stage = scoped
        .begin_clone(clone_request(req, &source, &target_view, generation))
        .map_err(fs_error)?;
    Ok(Prepared {
        source,
        target_view,
        stage,
    })
}

async fn execute(
    context: &TaskContext,
    task_id: &str,
    req: CloneInput,
    prep: Prepared,
    generation: String,
    access: Access,
) -> Result<Object, CallError> {
    let mut stage = Some(prep.stage);
    let mut throttle = Throttle::default();
    loop {
        let current = stage.take().expect("clone stage present");
        if context.is_cancellation_requested() {
            return match spawn_blocking(move || current.abort()).await {
                Ok(Ok(())) => Err(context.complete_cancelled()),
                Ok(Err(error)) => Err(CallError {
                    code: CallCode::OutcomeUnknown,
                    message: format!("取消后无法确认暂存目录已清理：{error}"),
                }),
                Err(_) => Err(unknown_stop()),
            };
        }
        let (returned, step) = spawn_blocking(move || {
            let mut stage = current;
            let result = stage.advance(SCAN_PAGES, COPY_BYTES);
            (stage, result)
        })
        .await
        .map_err(|_| unknown_stop())?;
        stage = Some(returned);
        match step {
            Ok(CloneStep::Continue(progress)) => {
                report(context, task_id, &progress, &mut throttle).await;
            }
            Ok(CloneStep::Done(receipt)) => {
                stage.take();
                // 发布已发生；此处回读目标绑定，失败按结果未知上报。
                // 目标视图是授权视图内的 file_path，固定按 file 视图回读（B1）。
                let target_view = prep.target_view.clone();
                let binding_generation = generation.clone();
                let binding = spawn_blocking(move || {
                    access
                        .recursive()
                        .bind_directory(&target_view, &binding_generation, false, false)
                        .map_err(fs_error)
                })
                .await
                .map_err(|_| unknown_stop())?
                .map_err(|error| CallError {
                    code: CallCode::OutcomeUnknown,
                    message: format!("克隆已发布但无法回读目标绑定：{}", error.message),
                })?;
                // B2：目标绑定证明必须与发布前暂存身份一致，否则绝不签发凭据。
                confirm_target_binding(&binding, &receipt.proof)?;
                return Ok(response(json!({
                    "nodeId": req.node_id,
                    "source": prep.source,
                    "target": binding,
                    "canonicalHostPath": binding.host_path,
                    "entries": receipt.entries,
                    "bytes": receipt.bytes,
                    "excludedTopLevel": receipt.excluded_top_level,
                })));
            }
            Err(error) => {
                let stage = stage.take().expect("clone stage present");
                let cleaned = spawn_blocking(move || stage.abort()).await;
                let mut failure = clone_failure(error);
                if !matches!(cleaned, Ok(Ok(()))) {
                    failure = CallError {
                        code: CallCode::OutcomeUnknown,
                        message: format!("{}；无法确认暂存已清理", failure.message),
                    };
                }
                return Err(failure);
            }
        }
    }
}

/// B2：发布后回读的目标绑定身份必须等于发布前暂存身份；不符说明目标
/// 在回读前被整体替换，按结果未知上报且不返回任何可删除凭据。
fn confirm_target_binding(
    binding: &DirectoryBinding,
    stage_proof: &DirectoryProof,
) -> Result<(), CallError> {
    if binding.proof == *stage_proof {
        return Ok(());
    }
    Err(CallError {
        code: CallCode::OutcomeUnknown,
        message: "克隆已发布但目标目录身份与暂存不一致，已拒绝签发删除凭据".into(),
    })
}

/// B10：克隆推进失败的确定性分级。执行器在发布前明确拒绝的错误
/// （目标冲突、源变化、权限等）保持确定的错误码；断链、超时等
/// 不确定失败一律升级为结果未知，绝不误报成功或失败。
fn clone_failure(error: std::io::Error) -> CallError {
    let definite = matches!(
        error.kind(),
        std::io::ErrorKind::AlreadyExists
            | std::io::ErrorKind::PermissionDenied
            | std::io::ErrorKind::InvalidData
            | std::io::ErrorKind::InvalidInput
            | std::io::ErrorKind::Unsupported
            | std::io::ErrorKind::NotFound
            | std::io::ErrorKind::CrossesDevices
            | std::io::ErrorKind::DirectoryNotEmpty
            | std::io::ErrorKind::NotADirectory
            | std::io::ErrorKind::IsADirectory
            | std::io::ErrorKind::StorageFull
            | std::io::ErrorKind::ReadOnlyFilesystem
            | std::io::ErrorKind::FileTooLarge
            | std::io::ErrorKind::QuotaExceeded
    );
    let mut failure = fs_error(error);
    if !definite {
        failure = CallError {
            code: CallCode::OutcomeUnknown,
            message: format!("克隆推进结果未知：{}", failure.message),
        };
    }
    failure
}

fn unknown_stop() -> CallError {
    CallError {
        code: CallCode::OutcomeUnknown,
        message: "文件执行已中断，无法确定原操作结果".into(),
    }
}

#[derive(Default)]
struct Throttle {
    last_phase: Option<&'static str>,
    entries: u64,
    bytes: u64,
    /// 首次调用因 last_phase 为 None 立即上报，无需真实时间基准。
    last: Option<Instant>,
}

fn phase_name(phase: ClonePhase) -> &'static str {
    match phase {
        ClonePhase::Scanning => "scanning",
        ClonePhase::Copying => "copying",
        ClonePhase::Committing => "committing",
    }
}

/// 节流：阶段切换立即上报，其余按 250ms / 64 项 / 16 MiB 合并。
fn progress_due(progress: &CloneProgress, state: &mut Throttle) -> bool {
    let phase = phase_name(progress.phase);
    let due = state.last_phase != Some(phase)
        || state
            .last
            .is_none_or(|last| last.elapsed() >= REPORT_INTERVAL)
        || progress.copied_entries.saturating_sub(state.entries) >= REPORT_ENTRIES
        || progress.copied_bytes.saturating_sub(state.bytes) >= REPORT_BYTES;
    if due {
        state.last_phase = Some(phase);
        state.last = Some(Instant::now());
        state.entries = progress.copied_entries;
        state.bytes = progress.copied_bytes;
    }
    due
}

async fn report(
    context: &TaskContext,
    task_id: &str,
    progress: &CloneProgress,
    state: &mut Throttle,
) {
    if !progress_due(progress, state) {
        return;
    }
    let _ = context
        .tasks
        .report_progress(
            task_id,
            TaskProgress {
                phase: phase_name(progress.phase).into(),
                bytes_transferred: progress.copied_bytes,
                total_bytes: progress.total_bytes,
                bytes_per_second: None,
            },
        )
        .await;
}

pub(crate) fn actions() -> Vec<Action> {
    let binding = directory::binding_schema();
    let mut input = json!({
        "type": "object",
        "additionalProperties": false,
        "required": ["nodeId", "source", "target"],
        "properties": {
            "nodeId": {"type": "string", "format": "uuid"},
            "source": {"type": "string"},
            "sourceView": {"type": "string", "enum": ["file", "host"]},
            "target": {"type": "string"},
            "targetView": {"type": "string", "enum": ["file", "host"]},
            "generation": {"type": "string"},
            "expectedSourceProof": {"type": "object", "required": ["identity", "birth"],
                "properties": {"identity": {"type": "string"}, "birth": {"type": ["string", "null"]}}},
            "excludeTopLevel": {"type": "array", "items": {"type": "string"}}
        }
    });
    input["required"] = json!(["nodeId", "source", "target"]);
    let mut task_input = input.clone();
    task_input["required"] = json!(["nodeId", "source", "target", "generation"]);
    vec![
        Action {
            name: SUBMIT.into(),
            input_schema: response(input),
            output_schema: response(
                json!({"type":"object","properties":{"taskId":{"type":"string"}}}),
            ),
        },
        Action {
            name: TASK.into(),
            input_schema: response(task_input),
            output_schema: response(json!({
                "type": "object",
                "additionalProperties": false,
                "required": ["nodeId", "source", "target", "canonicalHostPath", "entries", "bytes", "excludedTopLevel"],
                "properties": {
                    "nodeId": {"type": "string", "format": "uuid"},
                    "source": binding,
                    "target": binding,
                    "canonicalHostPath": {"type": "string"},
                    "entries": {"type": "integer"},
                    "bytes": {"type": "integer"},
                    "excludedTopLevel": {"type": "array", "items": {"type": "string"}}
                }
            })),
        },
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(target_os = "linux")]
    use crate::management::Manager;
    #[cfg(target_os = "linux")]
    use gsm_plugin_sdk::CallCode;
    #[cfg(target_os = "linux")]
    use std::fs;
    #[cfg(target_os = "linux")]
    use std::io;
    #[cfg(target_os = "linux")]
    use std::path::Path;

    fn input(values: Value) -> Object {
        values.as_object().cloned().expect("object")
    }

    /// B11：绝对路径样例按平台给出，Windows CI 用盘符路径同样成立。
    fn abs_paths() -> (String, String) {
        if cfg!(windows) {
            (r"C:\game".into(), r"C:\clone".into())
        } else {
            ("/game".into(), "/clone".into())
        }
    }

    fn parse_with(node: Uuid, values: Value) -> Result<CloneInput, CallError> {
        CloneInput::parse(node, &input(values))
    }

    #[test]
    fn parse_validates_node_paths_generation_and_excludes() {
        let node = Uuid::new_v4();
        let (source, target) = abs_paths();
        let base = json!({
            "nodeId": node,
            "source": source,
            "target": target,
        });
        assert_eq!(
            parse_with(node, base.clone())
                .ok()
                .unwrap()
                .exclude_top_level,
            [crate::saves::BACKUPS]
        );
        // nodeId 不匹配
        assert!(parse_with(Uuid::new_v4(), base.clone()).is_err());
        // 相对路径
        let mut bad = base.clone();
        bad["source"] = json!("game");
        assert!(parse_with(node, bad).is_err());
        // 源与目标相同
        let mut same = base.clone();
        same["target"] = base["source"].clone();
        assert!(parse_with(node, same).is_err());
        // 非法排除名单
        for bad in ["/", "..", ".", "a/b", "a\\b", "a\0b", ""] {
            let mut with = base.clone();
            with["excludeTopLevel"] = json!([bad]);
            assert!(parse_with(node, with).is_err(), "{bad:?}");
        }
        let mut ok = base.clone();
        ok["excludeTopLevel"] = json!([".gsm-mc-saves", ".gsm-mc-saves"]);
        assert_eq!(
            parse_with(node, ok).ok().expect("ok").exclude_top_level,
            [crate::saves::BACKUPS, ".gsm-mc-saves"]
        );
        // proof 校验：身份必填；birth 允许 null，仅在 Some 时校验内容。
        let mut proof = base.clone();
        proof["expectedSourceProof"] = json!({"identity": "", "birth": null});
        assert!(parse_with(node, proof.clone()).is_err());
        proof["expectedSourceProof"] = json!({"identity": "1:2", "birth": "0.0"});
        assert!(parse_with(node, proof.clone()).is_ok());
        // NIT 2：无创建时间的文件系统按原样回传 birth=null 不得被误拒。
        proof["expectedSourceProof"] = json!({"identity": "1:2", "birth": null});
        assert!(parse_with(node, proof.clone()).is_ok());
        proof["expectedSourceProof"] = json!({"identity": "1:2", "birth": ""});
        assert!(parse_with(node, proof.clone()).is_err());
        proof["expectedSourceProof"] = json!({"identity": "1:2", "birth": "b".repeat(129)});
        assert!(parse_with(node, proof).is_err());
        // generation 过长
        let mut long = base;
        long["generation"] = json!("g".repeat(129));
        assert!(parse_with(node, long).is_err());
    }

    /// B2：begin_clone 始终携带已绑定核实的源证明，即使用户未传
    /// expectedSourceProof。
    #[test]
    fn clone_request_always_pins_the_verified_source_proof() {
        let node = Uuid::new_v4();
        let (source, target) = abs_paths();
        let req = parse_with(
            node,
            json!({"nodeId": node, "source": source, "target": target}),
        )
        .ok()
        .expect("parse");
        let binding = DirectoryBinding {
            file_path: "/srv-game".into(),
            host_path: "/srv/game".into(),
            generation: "test".into(),
            can_remove: true,
            proof: DirectoryProof {
                identity: "1:2".into(),
                birth: Some("0.0".into()),
            },
        };
        let request = clone_request(&req, &binding, "/srv-clone", "test");
        assert_eq!(request.source, "/srv-game");
        assert_eq!(request.target, "/srv-clone");
        assert_eq!(request.expected_source, Some(&binding.proof));
    }

    /// B2：目标绑定身份与暂存证明不符时按结果未知上报，绝不签发凭据。
    #[test]
    fn target_binding_mismatch_is_outcome_unknown() {
        let binding = DirectoryBinding {
            file_path: "/clone".into(),
            host_path: "/srv/clone".into(),
            generation: "test".into(),
            can_remove: true,
            proof: DirectoryProof {
                identity: "1:9".into(),
                birth: Some("0.0".into()),
            },
        };
        let staged = DirectoryProof {
            identity: "1:2".into(),
            birth: Some("0.0".into()),
        };
        assert!(confirm_target_binding(&binding, &staged).is_err());
        assert!(confirm_target_binding(&binding, &binding.proof).is_ok());
    }

    /// B10：确定失败保持确定错误码，超时/断链等不确定失败升级为结果未知。
    #[test]
    fn clone_failures_are_classified_by_certainty() {
        let conflict = std::io::Error::from(std::io::ErrorKind::AlreadyExists);
        assert!(matches!(
            clone_failure(conflict).code,
            CallCode::InvalidArgument
        ));
        let swapped =
            std::io::Error::new(std::io::ErrorKind::InvalidData, "源目录在克隆期间发生变化");
        assert!(matches!(
            clone_failure(swapped).code,
            CallCode::InvalidArgument
        ));
        let timeout = std::io::Error::from(std::io::ErrorKind::TimedOut);
        assert!(matches!(
            clone_failure(timeout).code,
            CallCode::OutcomeUnknown
        ));
        let aborted = std::io::Error::from(std::io::ErrorKind::ConnectionAborted);
        assert!(matches!(
            clone_failure(aborted).code,
            CallCode::OutcomeUnknown
        ));
        // B8：EDQUOT/EFBIG（配额与单文件大小上限）在暂存清理成功后
        // 是发布前的明确失败，必须保持确定错误而非结果未知。
        for kind in [
            std::io::ErrorKind::QuotaExceeded,
            std::io::ErrorKind::FileTooLarge,
        ] {
            let definite = std::io::Error::from(kind);
            assert!(
                !matches!(clone_failure(definite).code, CallCode::OutcomeUnknown),
                "{kind:?} 必须是确定失败"
            );
        }
    }

    /// B1：目标文件视图拼接按平台走 `Path::join`，不手工硬拼 `/`。
    #[test]
    fn target_file_view_joins_per_platform() {
        if cfg!(windows) {
            assert_eq!(
                target_file_view(r"\\?\C:\games", "new").ok().as_deref(),
                Some(r"\\?\C:\games\new")
            );
            assert_eq!(
                target_file_view(r"C:\games", "clone").ok().as_deref(),
                Some(r"C:\games\clone")
            );
        } else {
            assert_eq!(
                target_file_view("/srv-games", "new").ok().as_deref(),
                Some("/srv-games/new")
            );
            // 末段带根前缀样的名字不会被二次剥根。
            assert_eq!(
                target_file_view("/srv", "srv-games").ok().as_deref(),
                Some("/srv/srv-games")
            );
        }
    }

    #[test]
    fn throttle_reports_stage_changes_and_coalesces_samples() {
        let clone = CloneProgress {
            phase: ClonePhase::Scanning,
            copied_entries: 10,
            total_entries: None,
            copied_bytes: 0,
            total_bytes: None,
        };
        let mut state = Throttle::default();
        assert!(progress_due(&clone, &mut state));
        assert_eq!(state.last_phase, Some("scanning"));
        // 同阶段且未达阈值：合并不上报
        let again = CloneProgress {
            phase: ClonePhase::Scanning,
            copied_entries: 12,
            total_entries: None,
            copied_bytes: 1,
            total_bytes: None,
        };
        assert!(!progress_due(&again, &mut state));
        // 阶段切换立即上报
        let copying = CloneProgress {
            phase: ClonePhase::Copying,
            copied_entries: 12,
            total_entries: Some(100),
            copied_bytes: 1,
            total_bytes: Some(1000),
        };
        assert!(progress_due(&copying, &mut state));
        assert_eq!(state.last_phase, Some("copying"));
        // 条目阈值
        let mut state = Throttle::default();
        let mut sample = CloneProgress {
            phase: ClonePhase::Copying,
            copied_entries: 0,
            total_entries: Some(1000),
            copied_bytes: 0,
            total_bytes: Some(1000),
        };
        assert!(progress_due(&sample, &mut state));
        sample.copied_entries = REPORT_ENTRIES;
        assert!(progress_due(&sample, &mut state));
        sample.copied_entries = REPORT_ENTRIES + 1;
        assert!(!progress_due(&sample, &mut state));
    }

    #[cfg(target_os = "linux")]
    struct Fixture {
        dir: tempfile::TempDir,
        access: Access,
        scope: DirectoryBinding,
    }

    #[cfg(target_os = "linux")]
    impl Fixture {
        fn new() -> Result<Self, CallError> {
            let dir = tempfile::tempdir().map_err(|e| CallError::invalid(e.to_string()))?;
            fs::create_dir(dir.path().join("game"))
                .map_err(|e| CallError::invalid(e.to_string()))?;
            let access =
                Access::test_executor(dir.path()).map_err(|e| CallError::invalid(e.to_string()))?;
            let scope = access
                .bind_directory("/game", "test", false, false)
                .map_err(fs_error)?;
            Ok(Self { dir, access, scope })
        }
    }

    #[cfg(target_os = "linux")]
    fn seed_tree(game: &Path) -> io::Result<()> {
        fs::write(game.join("run.sh"), b"#!/bin/sh\necho hi")?;
        fs::create_dir(game.join("sub"))?;
        fs::write(game.join("sub/data"), b"value")?;
        fs::create_dir(game.join(".gsm-mc-saves"))?;
        fs::create_dir(game.join(crate::saves::BACKUPS))?;
        fs::create_dir(game.join("sub").join(crate::saves::BACKUPS))?;
        fs::write(game.join(".gsm-mc-saves/world"), b"top")?;
        fs::write(game.join("sub/.gsm-mc-saves"), b"deep-name")?;
        Ok(())
    }

    #[cfg(target_os = "linux")]
    fn task_call(values: Value) -> Call {
        Call {
            request_id: "request".into(),
            action: TASK.into(),
            input: input(values),
        }
    }

    #[cfg(target_os = "linux")]
    fn io_error(error: io::Error) -> String {
        error.to_string()
    }

    /// B1：targetView=host 正常克隆，目标绑定按 file 视图回读，
    /// 包括嵌套目录名撞授权根前缀的场景（不得二次剥根）。
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn clone_task_supports_host_target_view_without_double_stripping() -> Result<(), String> {
        let fixture = Fixture::new().map_err(|e| e.message)?;
        seed_tree(&fixture.dir.path().join("game")).map_err(io_error)?;
        let node = Uuid::new_v4();
        let manager = Manager::new(fixture.access.clone(), node);
        let root = fixture.dir.path().to_path_buf();
        // 嵌套目录名撞授权根前缀：<root>/tmp/<root-name>/host-clone。
        let root_name = root
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or("fixture root name")?
            .to_string();
        let nested = root.join("tmp").join(&root_name);
        fs::create_dir_all(&nested).map_err(io_error)?;
        for (target_host, expected_file_view) in [
            (root.join("host-clone"), "/host-clone".to_string()),
            (
                nested.join("host-clone"),
                format!("/tmp/{root_name}/host-clone"),
            ),
        ] {
            let values = json!({
                "nodeId": node,
                "source": "/game",
                "sourceView": "file",
                "target": target_host.to_str().ok_or("utf-8")?,
                "targetView": "host",
                "generation": "test",
            });
            let (context, _cancel) = TaskContext::cancellation_signal_for_test();
            let receipt: Value = handle(&manager, task_call(values), context)
                .await
                .map_err(|e| e.message)?
                .into();
            let target = receipt["target"].clone();
            assert_eq!(target["canRemove"], json!(true));
            assert_eq!(target["filePath"], json!(expected_file_view));
            assert_eq!(
                target["hostPath"],
                json!(target_host.to_str().ok_or("utf-8")?)
            );
            assert_eq!(
                fs::read(target_host.join("sub/data")).map_err(io_error)?,
                b"value"
            );
        }
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn clone_task_executes_and_returns_contract_receipt() -> Result<(), String> {
        let fixture = Fixture::new().map_err(|e| e.message)?;
        seed_tree(&fixture.dir.path().join("game")).map_err(io_error)?;
        let node = Uuid::new_v4();
        let manager = Manager::new(fixture.access.clone(), node);
        let values = json!({
            "nodeId": node,
            "source": "/game",
            "sourceView": "file",
            "target": "/clone",
            "targetView": "file",
            "excludeTopLevel": [".gsm-mc-saves"],
            "generation": "test",
        });
        let (context, _cancel) = TaskContext::cancellation_signal_for_test();
        let receipt: Value = handle(&manager, task_call(values.clone()), context)
            .await
            .map_err(|e| e.message)?
            .into();
        assert_eq!(receipt["nodeId"], json!(node));
        assert_eq!(
            receipt["excludedTopLevel"],
            json!([crate::saves::BACKUPS, ".gsm-mc-saves"])
        );
        assert!(
            !fixture
                .dir
                .path()
                .join("clone")
                .join(crate::saves::BACKUPS)
                .exists()
        );
        assert!(
            !fixture
                .dir
                .path()
                .join("clone/sub")
                .join(crate::saves::BACKUPS)
                .exists()
        );
        assert_eq!(receipt["entries"], 4);
        assert_eq!(receipt["bytes"], 31);
        let target = receipt["target"].clone();
        assert_eq!(target["canRemove"], json!(true));
        assert_eq!(target["filePath"], json!("/clone"));
        assert_eq!(receipt["canonicalHostPath"], target["hostPath"].clone());
        assert_eq!(
            receipt["source"],
            serde_json::to_value(&fixture.scope).unwrap()
        );
        assert_eq!(
            fs::read(fixture.dir.path().join("clone/sub/data")).unwrap(),
            b"value"
        );
        assert_eq!(
            fs::read(fixture.dir.path().join("clone/sub/.gsm-mc-saves")).unwrap(),
            b"deep-name"
        );
        assert!(!fixture.dir.path().join("clone/.gsm-mc-saves").exists());
        assert!(fixture.dir.path().join("game/run.sh").exists());
        assert_eq!(
            fs::read_dir(fixture.dir.path().join(".stage"))
                .unwrap()
                .count(),
            0
        );
        // 确认 output_schema 与回执字段一致（键完全覆盖）。
        let schema = actions()
            .into_iter()
            .find(|action| action.name == TASK)
            .expect("task action registered");
        let required: Vec<String> = schema
            .output_schema
            .get("required")
            .and_then(Value::as_array)
            .expect("required")
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect();
        for key in required {
            assert!(
                receipt.as_object().expect("object").contains_key(&key),
                "missing receipt key {key}"
            );
        }
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn clone_task_reports_cancellation_with_clean_staging() -> Result<(), String> {
        let fixture = Fixture::new().map_err(|e| e.message)?;
        seed_tree(&fixture.dir.path().join("game")).map_err(io_error)?;
        let node = Uuid::new_v4();
        let manager = Manager::new(fixture.access.clone(), node);
        let values = json!({
            "nodeId": node,
            "source": "/game",
            "target": "/clone",
            "generation": "test",
        });
        let (context, cancel) = TaskContext::cancellation_signal_for_test();
        cancel.send(true).expect("send cancel");
        let error = handle(&manager, task_call(values), context)
            .await
            .expect_err("cancelled");
        assert!(matches!(error.code, CallCode::Cancelled));
        assert!(!fixture.dir.path().join("clone").exists());
        assert_eq!(
            fs::read_dir(fixture.dir.path().join(".stage"))
                .unwrap()
                .count(),
            0
        );
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn clone_task_rejects_stale_generation_and_wrong_proof() -> Result<(), String> {
        let fixture = Fixture::new().map_err(|e| e.message)?;
        seed_tree(&fixture.dir.path().join("game")).map_err(io_error)?;
        let node = Uuid::new_v4();
        let manager = Manager::new(fixture.access.clone(), node);
        let (context, _cancel) = TaskContext::cancellation_signal_for_test();
        let stale = json!({
            "nodeId": node,
            "source": "/game",
            "target": "/clone",
            "generation": "other",
        });
        let error = handle(&manager, task_call(stale), context)
            .await
            .expect_err("stale");
        assert!(matches!(error.code, CallCode::Unavailable));
        let (context, _cancel) = TaskContext::cancellation_signal_for_test();
        let wrong_proof = json!({
            "nodeId": node,
            "source": "/game",
            "target": "/clone",
            "generation": "test",
            "expectedSourceProof": {"identity": "9:9", "birth": "0"},
        });
        let error = handle(&manager, task_call(wrong_proof), context)
            .await
            .expect_err("wrong proof");
        assert!(matches!(error.code, CallCode::InvalidArgument));
        assert!(!fixture.dir.path().join("clone").exists());
        assert_eq!(
            fs::read_dir(fixture.dir.path().join(".stage"))
                .unwrap()
                .count(),
            0
        );
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn capabilities_report_clone_version() -> Result<(), String> {
        let fixture = Fixture::new().map_err(|e| e.message)?;
        let node = Uuid::new_v4();
        let manager = Manager::new(fixture.access.clone(), node);
        let access = fixture.access.clone();
        let out: Value = manager
            .bridge_short(move || {
                crate::directory::query(
                    &access,
                    node,
                    "file.directoryCapabilities",
                    &input(json!({})),
                )
            })
            .await
            .map_err(|e| e.message)?
            .into();
        assert_eq!(out["cloneVersion"], json!(1));
        assert_eq!(out["bindingVersion"], json!(1));
        Ok(())
    }
}
