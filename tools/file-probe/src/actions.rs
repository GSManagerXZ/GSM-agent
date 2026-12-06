use crate::transfer;
use gsm_file_sdk::FileClient;
use gsm_plugin_sdk::{
    Action, BridgeError, Call, CallCode, CallError, Object, TaskContext, TaskErrorCode,
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};

pub const FILE_TASK: &str = "probe.fileTask";
const SUBMIT: &str = "probe.submit";
const PING: &str = "probe.ping";
const LIST: &str = "probe.list";
const STAT: &str = "probe.stat";
const CREATE_DIR: &str = "probe.createDir";
const MOVE: &str = "probe.move";
const DELETE: &str = "probe.delete";

pub fn catalog() -> Vec<Action> {
    let operations =
        json!({"type":"string", "enum":["write","abort","cancelWrite","read","copy","removeTree"]});
    [
        (PING, json!({}), vec![]),
        (LIST, json!({"path":path_schema(),"limit":{"type":"integer","minimum":1,"maximum":64},"cursor":{"type":"string"}}), vec!["path"]),
        (STAT, json!({"path":path_schema()}), vec!["path"]),
        (CREATE_DIR, json!({"path":path_schema()}), vec!["path"]),
        (MOVE, json!({"source":path_schema(),"target":path_schema()}), vec!["source", "target"]),
        (DELETE, json!({"path":path_schema()}), vec!["path"]),
        (SUBMIT, json!({"operation": operations,"path":path_schema(),"target":path_schema(),"replace":{"type":"boolean"},"revision":{"type":"string"},"confirm":{"type":"boolean"}}), vec!["operation", "path"]),
        (FILE_TASK, json!({"request":{"type":"object"},"generation":{"type":"string"},"identity":{"type":["string","null"]}}), vec!["request", "generation"]),
    ].into_iter().map(|(name, properties, required)| Action {
        name: name.into(),
        input_schema: object(json!({"type":"object", "additionalProperties":false, "properties":properties, "required":required})),
        output_schema: object(json!({"type":"object"})),
    }).collect()
}

fn path_schema() -> Value {
    json!({"type":"string", "minLength":1})
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PathArg {
    path: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MoveArgs {
    source: String,
    target: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListArgs {
    path: String,
    limit: Option<f64>,
    cursor: Option<String>,
}

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum Operation {
    Write,
    Abort,
    CancelWrite,
    Read,
    Copy,
    RemoveTree,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Submission {
    pub operation: Operation,
    pub path: String,
    pub target: Option<String>,
    #[serde(default)]
    pub replace: bool,
    pub revision: Option<String>,
    #[serde(default)]
    pub confirm: bool,
}

impl Submission {
    fn validate(&self) -> Result<(), CallError> {
        let write = matches!(
            self.operation,
            Operation::Write | Operation::Abort | Operation::CancelWrite
        );
        if self.path.is_empty()
            || self.target.as_deref() == Some("")
            || self.revision.as_deref() == Some("")
            || matches!(self.operation, Operation::Copy) != self.target.is_some()
            || matches!(self.operation, Operation::RemoveTree) != self.confirm
            || (!write && (self.replace || self.revision.is_some()))
            || (self.replace && self.revision.is_some())
        {
            return Err(CallError::invalid(
                "操作参数不完整、与操作不匹配，或递归删除未明确确认",
            ));
        }
        Ok(())
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct FileTask {
    pub request: Submission,
    pub generation: String,
    pub identity: Option<String>,
}

pub async fn dispatch(call: Call, context: TaskContext) -> Result<Object, CallError> {
    let client = FileClient::new(context.bridge.clone());
    match call.action.as_str() {
        PING => Ok(object(json!({"ready":true,"pid":std::process::id()}))),
        LIST => {
            let args: ListArgs = decode(call.input)?;
            let limit = args.limit.unwrap_or(16.0);
            if !(1.0..=64.0).contains(&limit) || limit.fract() != 0.0 {
                return Err(CallError::invalid("此验收探针每页允许 1 至 64 项"));
            }
            let page = client
                .list(&args.path, limit as u32, args.cursor.as_deref())
                .await
                .map_err(bridge_error)?;
            Ok(object(
                json!({"entries":page.entries,"generation":page.generation,"nextCursor":page.next_cursor}),
            ))
        }
        STAT => {
            let args: PathArg = decode(call.input)?;
            let entry = client.stat(&args.path).await.map_err(bridge_error)?;
            Ok(object(json!({"entry":entry})))
        }
        CREATE_DIR | DELETE => {
            let args: PathArg = decode(call.input)?;
            if call.action == CREATE_DIR {
                client.create_dir(&args.path).await.map_err(bridge_error)?;
            } else {
                client.delete(&args.path).await.map_err(bridge_error)?;
            }
            Ok(Object::new())
        }
        MOVE => {
            let args: MoveArgs = decode(call.input)?;
            client
                .move_path(&args.source, &args.target)
                .await
                .map_err(bridge_error)?;
            Ok(Object::new())
        }
        SUBMIT => {
            let request: Submission = decode(call.input)?;
            request.validate()?;
            let generation = client.generation().await.map_err(bridge_error)?;
            let identity = if matches!(request.operation, Operation::RemoveTree) {
                Some(
                    client
                        .stat(&request.path)
                        .await
                        .map_err(bridge_error)?
                        .identity,
                )
            } else {
                None
            };
            let binding = object(json!(FileTask {
                request,
                generation,
                identity
            }));
            let receipt = context
                .tasks
                .submit(FILE_TASK, call.request_id, binding)
                .await
                .map_err(|err| CallError {
                    code: match err.code {
                        TaskErrorCode::InvalidArgument | TaskErrorCode::Conflict => {
                            CallCode::InvalidArgument
                        }
                        TaskErrorCode::ResourceExhausted => CallCode::ResourceExhausted,
                        TaskErrorCode::NotFound => CallCode::NotFound,
                        TaskErrorCode::FailedPrecondition => CallCode::Unavailable,
                        TaskErrorCode::Unavailable => CallCode::OutcomeUnknown,
                        TaskErrorCode::Internal => CallCode::Internal,
                    },
                    message: err.message,
                })?;
            Ok(object(
                json!({"taskId":receipt.task_id,"state":receipt.state}),
            ))
        }
        FILE_TASK => {
            let task: FileTask = decode(call.input)?;
            task.request.validate()?;
            transfer::run(task, &context).await
        }
        _ => Err(CallError::unknown_action()),
    }
}

fn decode<T: DeserializeOwned>(input: Object) -> Result<T, CallError> {
    serde_json::from_value(Value::Object(input))
        .map_err(|err| CallError::invalid(format!("参数格式不正确：{err}")))
}

pub fn object(value: Value) -> Object {
    match value {
        Value::Object(fields) => fields,
        _ => unreachable!("验收探针仅构造对象回执"),
    }
}

pub fn bridge_error(err: BridgeError) -> CallError {
    let code = match err.code.as_str() {
        "invalidArgument" | "alreadyExists" | "conflict" | "revisionMismatch" => {
            CallCode::InvalidArgument
        }
        "notFound" => CallCode::NotFound,
        "missing" | "disabled" | "incompatible" | "notReady" | "unavailable" => {
            CallCode::Unavailable
        }
        "resourceExhausted" => CallCode::ResourceExhausted,
        "outcomeUnknown" => CallCode::OutcomeUnknown,
        _ => CallCode::Internal,
    };
    CallError {
        code,
        message: err.to_string(),
    }
}
