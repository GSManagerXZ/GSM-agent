use super::link::{Failure, Link};
use crate::model::{CreateSpec, Request, Response, RunInfo, RunRef};
use gsm_plugin_sdk::{Action, Call, CallError, Object, TaskContext};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use uuid::Uuid;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct CreateInput {
    operation_key: Uuid,
    program: String,
    #[serde(default)]
    args: Vec<String>,
    cwd: Option<String>,
    #[serde(deserialize_with = "terminal_dimension")]
    cols: u16,
    #[serde(deserialize_with = "terminal_dimension")]
    rows: u16,
}

fn terminal_dimension<'de, D: serde::Deserializer<'de>>(decoder: D) -> Result<u16, D::Error> {
    let dimension = f64::deserialize(decoder)?;
    if dimension.fract() == 0.0 && (1.0..=f64::from(u16::MAX)).contains(&dimension) {
        Ok(dimension as u16)
    } else {
        Err(serde::de::Error::custom("终端尺寸须为正整数"))
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RunInput {
    run: WireRun,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct WireRun {
    instance_id: String,
    run_id: Uuid,
}

pub(super) fn declarations() -> Vec<Action> {
    let run = json!({"type":"object", "required":["instanceId","runId"], "additionalProperties":false,
        "properties":{"instanceId":{"type":"string","minLength":1}, "runId":{"type":"string","format":"uuid"}}});
    let selected = json!({"type":"object", "required":["run"], "additionalProperties":false, "properties":{"run":run}});
    let info = json!({"type":"object", "required":["run","operationKey","program","startedAtUnixMs","cols","rows","state","exit"],
        "properties":{"run":run,"operationKey":{"type":"string","format":"uuid"},"program":{"type":"string"},
            "startedAtUnixMs":{"type":"integer"},"cols":{"type":"integer"},"rows":{"type":"integer"},
            "state":{"enum":["running","exited","stopping","stopped"]},"exit":{"type":["object","null"]}}});
    vec![
        action(
            "create",
            json!({"type":"object", "additionalProperties":false,
            "required":["operationKey","program","cols","rows"],
            "properties":{"operationKey":{"type":"string","format":"uuid"},"program":{"type":"string","minLength":1},
                "args":{"type":"array","items":{"type":"string"}},"cwd":{"type":["string","null"]},
                "cols":{"type":"integer","minimum":1,"maximum":crate::model::MAX_COLS},
                "rows":{"type":"integer","minimum":1,"maximum":crate::model::MAX_ROWS}}}),
            json!({"type":"object","required":["run","replayed"],"properties":{"run":info,"replayed":{"type":"boolean"}}}),
        ),
        action(
            "list",
            json!({"type":"object","additionalProperties":false}),
            json!({"type":"object","required":["runs"],"properties":{"runs":{"type":"array","items":info}}}),
        ),
        action(
            "get",
            selected.clone(),
            json!({"type":"object","required":["run"],"properties":{"run":info}}),
        ),
        action(
            "stop",
            selected,
            json!({"type":"object","required":["run","stopped"],"properties":{"run":run,"stopped":{"type":"boolean"}}}),
        ),
    ]
}

fn action(name: &str, input: Value, output: Value) -> Action {
    Action {
        name: name.into(),
        input_schema: object(input),
        output_schema: object(output),
    }
}

pub(super) async fn invoke(
    link: &Link,
    call: Call,
    task: TaskContext,
) -> Result<Object, CallError> {
    if matches!(call.action.as_str(), "create" | "stop") && task.task_id.is_none() {
        return Err(CallError::invalid("创建和停止终端必须由宿主持久任务派发"));
    }
    dispatch(link, call)
        .await
        .map(object)
        .map_err(Failure::into_call)
}

async fn dispatch(link: &Link, call: Call) -> Result<Value, Failure> {
    let input = Value::Object(call.input);
    match call.action.as_str() {
        "create" => {
            let input: CreateInput = parse(input)?;
            create(link, create_spec(input)?).await
        }
        "list" => {
            if !input.as_object().is_some_and(Object::is_empty) {
                return Err(Failure::invalid("列出终端无需参数"));
            }
            let Response::Listed { runs, .. } = link
                .request(Request::List {
                    request_id: Uuid::new_v4(),
                })
                .await?
            else {
                return Err(Failure::unexpected("列出"));
            };
            Ok(json!({ "runs": runs.iter().map(run_info).collect::<Vec<_>>() }))
        }
        "get" => {
            let run = select_run(input)?;
            let actual = fetch(link, &run).await?;
            Ok(json!({ "run": run_info(&actual) }))
        }
        "stop" => {
            let run = select_run(input)?;
            let request_id = stable_id(b"stop", call.request_id.as_bytes());
            match link
                .request(Request::Stop {
                    request_id,
                    run: run.clone(),
                })
                .await
            {
                Ok(Response::Stopped {
                    run: actual,
                    stopped,
                    ..
                }) if actual == run => Ok(json!({ "run": run_ref(&actual), "stopped": stopped })),
                Ok(_) => Err(Failure::unknown(
                    "停止请求已派发，但 Runner 回执与原运行不匹配；请查询原运行",
                )),
                Err(error) => Err(error),
            }
        }
        _ => Err(Failure::not_found("找不到终端动作")),
    }
}

trait CreateLink {
    fn owner_id(&self) -> Uuid;
    fn send(&self, request: Request) -> impl Future<Output = Result<Response, Failure>> + Send;
}

impl CreateLink for Link {
    fn owner_id(&self) -> Uuid {
        self.owner_id()
    }

    async fn send(&self, request: Request) -> Result<Response, Failure> {
        self.request(request).await
    }
}

async fn create(link: &impl CreateLink, spec: CreateSpec) -> Result<Value, Failure> {
    let operation_key = spec.operation_key;
    let digest = spec
        .fingerprint()
        .map_err(|_| Failure::internal("无法计算创建请求摘要"))?;
    if let Some(run) = find(link, operation_key, digest).await? {
        return Ok(created(&run, true));
    }
    let request_id = stable_id(b"create", operation_key.as_bytes());
    let unknown = match link.send(Request::Create { request_id, spec }).await {
        Ok(Response::Created { run, replayed, .. })
            if run.operation_key == operation_key && exact_native_run(&run.run) =>
        {
            return Ok(created(&run, replayed));
        }
        Ok(_) => Failure::unknown("Runner 未返回与原操作键匹配的创建回执"),
        Err(error) if error.is_unknown() => error,
        Err(error) => return Err(error),
    };
    // 已发送过创建；只核对这次原业务操作，不根据空结果再次派发。
    match find(link, operation_key, digest).await {
        Ok(Some(run)) => Ok(created(&run, true)),
        _ => Err(unknown.with_context(format!(
            "创建结果未知；请保留原 operationKey {operation_key} 核对，勿用新键重试"
        ))),
    }
}

async fn find(
    link: &impl CreateLink,
    key: Uuid,
    digest: [u8; 32],
) -> Result<Option<RunInfo>, Failure> {
    match link
        .send(Request::FindOperation {
            request_id: Uuid::new_v4(),
            operation_key: key,
            spec_fingerprint: hex::encode(digest),
        })
        .await?
    {
        Response::OperationFound { owner_id, run, .. }
            if owner_id == link.owner_id()
                && run.operation_key == key
                && exact_native_run(&run.run) =>
        {
            Ok(Some(run))
        }
        Response::OperationNotFound { owner_id, .. } if owner_id == link.owner_id() => Ok(None),
        Response::OperationPending { owner_id, .. } if owner_id == link.owner_id() => Err(
            Failure::unknown("原创建操作仍在处理；请按同一操作键核对，不要重新提交"),
        ),
        _ => Err(Failure::unexpected("核对创建操作")),
    }
}

pub(super) async fn fetch(link: &Link, run: &RunRef) -> Result<RunInfo, Failure> {
    match link
        .request(Request::Get {
            request_id: Uuid::new_v4(),
            run: run.clone(),
        })
        .await?
    {
        Response::Found { run: actual, .. } if actual.run == *run => Ok(actual),
        _ => Err(Failure::unexpected("查询运行代次")),
    }
}

pub(super) fn parse_ref(instance_id: String, run_id: &str) -> Result<RunRef, Failure> {
    let run_id = Uuid::parse_str(run_id).map_err(|_| Failure::invalid("运行代次不是有效 UUID"))?;
    if instance_id.is_empty() || run_id.is_nil() {
        return Err(Failure::invalid("运行标识不能为空"));
    }
    Ok(RunRef {
        instance_id,
        run_id,
    })
}

fn select_run(input: Value) -> Result<RunRef, Failure> {
    let RunInput { run } = parse(input)?;
    parse_ref(run.instance_id, &run.run_id.to_string())
}

fn create_spec(input: CreateInput) -> Result<CreateSpec, Failure> {
    if input.operation_key.is_nil() {
        return Err(Failure::invalid("operationKey 必须是非零 UUID"));
    }
    let spec = CreateSpec {
        operation_key: input.operation_key,
        program: input.program,
        args: input.args,
        cwd: input.cwd,
        cols: input.cols,
        rows: input.rows,
    };
    spec.validate()
        .map_err(|error| Failure::invalid(format!("创建终端参数无效：{error}")))?;
    Ok(spec)
}

fn exact_native_run(run: &RunRef) -> bool {
    !run.run_id.is_nil() && *run == RunRef::new(run.run_id)
}

fn stable_id(action: &[u8], key: &[u8]) -> Uuid {
    let mut hasher = Sha256::new();
    hasher.update(b"gsm/terminal.pty/worker/v1\0");
    hasher.update(action);
    hasher.update([0]);
    hasher.update(key);
    let mut bytes = [0; 16];
    bytes.copy_from_slice(&hasher.finalize()[..16]);
    Uuid::from_bytes(bytes)
}

fn parse<T: serde::de::DeserializeOwned>(value: Value) -> Result<T, Failure> {
    serde_json::from_value(value)
        .map_err(|error| Failure::invalid(format!("终端参数格式错误：{error}")))
}

fn object(value: Value) -> Object {
    match value {
        Value::Object(value) => value,
        _ => unreachable!("终端动作返回对象"),
    }
}

fn created(run: &RunInfo, replayed: bool) -> Value {
    json!({ "run": run_info(run), "replayed": replayed })
}

fn run_ref(run: &RunRef) -> Value {
    json!({ "instanceId": run.instance_id, "runId": run.run_id })
}

fn run_info(info: &RunInfo) -> Value {
    json!({"run":run_ref(&info.run),"operationKey":info.operation_key,"program":info.program,
        "startedAtUnixMs":info.started_at_unix_ms,"cols":info.cols,"rows":info.rows,
        "state":info.state,"exit":info.exit})
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unregistered_program_arguments_and_cwd_pass_unchanged() {
        let key = Uuid::new_v4();
        let input = json!({"operationKey":key,"program":"E:\\games dir\\server.exe", "args":["a b", "x & y", "\"z\""],
            "cwd":"D:\\a b", "cols":80.0, "rows":24.0});
        let spec = create_spec(parse(input).unwrap()).unwrap();
        assert_eq!(spec.operation_key, key);
        assert_eq!(spec.program, "E:\\games dir\\server.exe");
        assert_eq!(spec.args, ["a b", "x & y", "\"z\""]);
        assert_eq!(spec.cwd.as_deref(), Some("D:\\a b"));
    }

    #[test]
    fn adding_a_second_run_target_or_invalid_dimensions_is_rejected() {
        let key = Uuid::new_v4();
        let input = json!({"operationKey":key,"program":"somewhere", "cols":0, "rows":24});
        assert!(parse::<CreateInput>(input).is_err());
        let fraction = json!({"operationKey":key,"program":"somewhere", "cols":80.5, "rows":24.0});
        assert!(parse::<CreateInput>(fraction).is_err());
        let run = RunRef::new(key);
        assert!(select_run(json!({"run":run_ref(&run),"runId":key})).is_err());
        assert_eq!(select_run(json!({"run":run_ref(&run)})).unwrap(), run);
    }

    struct Script {
        owner_id: Uuid,
        replies: std::sync::Mutex<std::collections::VecDeque<Result<Response, Failure>>>,
        sent: std::sync::Mutex<Vec<Request>>,
    }

    impl CreateLink for Script {
        fn owner_id(&self) -> Uuid {
            self.owner_id
        }

        async fn send(&self, request: Request) -> Result<Response, Failure> {
            self.sent.lock().unwrap().push(request);
            self.replies
                .lock()
                .unwrap()
                .pop_front()
                .expect("不应额外派发")
        }
    }

    #[tokio::test]
    async fn unknown_create_is_only_checked_and_never_dispatched_again() {
        let key = Uuid::new_v4();
        let owner = Uuid::new_v4();
        let id = Uuid::new_v4();
        let spec = create_spec(
            parse(json!({"operationKey":key,"program":"sh","cols":80,"rows":24})).unwrap(),
        )
        .unwrap();
        let absent = || {
            Ok(Response::OperationNotFound {
                owner_id: owner,
                request_id: id,
            })
        };
        let link = Script {
            owner_id: owner,
            replies: std::sync::Mutex::new(
                [absent(), Err(Failure::unknown("回执未送达")), absent()].into(),
            ),
            sent: std::sync::Mutex::new(Vec::new()),
        };
        assert!(create(&link, spec.clone()).await.unwrap_err().is_unknown());
        assert!(matches!(&link.sent.lock().unwrap()[..],
            [Request::FindOperation {..}, Request::Create {request_id, ..}, Request::FindOperation {..}]
            if *request_id == stable_id(b"create", key.as_bytes())));
        let new_run = RunRef::new(Uuid::new_v4());
        let found = Response::OperationFound {
            request_id: id,
            owner_id: owner,
            run: RunInfo {
                run: new_run.clone(),
                operation_key: key,
                program: spec.program.clone(),
                started_at_unix_ms: 1,
                cols: 80,
                rows: 24,
                state: crate::model::RunState::Running,
                exit: None,
            },
        };
        let link = Script {
            owner_id: owner,
            replies: std::sync::Mutex::new(
                [absent(), Err(Failure::unknown("回执未送达")), Ok(found)].into(),
            ),
            sent: std::sync::Mutex::new(Vec::new()),
        };
        let result = create(&link, spec).await.unwrap();
        assert_eq!(result["run"]["run"], run_ref(&new_run));
        assert_eq!(result["replayed"], true);
    }

    #[test]
    fn request_identity_is_stable_and_namespaced() {
        let key = Uuid::new_v4();
        assert_eq!(
            stable_id(b"create", key.as_bytes()),
            stable_id(b"create", key.as_bytes())
        );
        assert_ne!(
            stable_id(b"create", key.as_bytes()),
            stable_id(b"stop", key.as_bytes())
        );
    }
}
