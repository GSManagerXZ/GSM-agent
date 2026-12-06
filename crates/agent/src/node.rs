mod resources;
mod terminal;
mod transfer;

use crate::lifecycle::{RouteError, Runtime};
use crate::plugin_management::PluginAdmin;
use crate::store::valid_identifier;
use crate::worker::InvokeError;
use gsm_node_api::{Backend, TaskManagement, proto};
use gsm_plugin_sdk::{CallCode, Object, TaskError, TaskErrorCode, TaskSnapshot, TaskState};
use prost_types::{ListValue, Struct, Value as ProtoValue, value::Kind};
use serde_json::{Number, Value};
use std::sync::Arc;
use tonic::Status;

pub struct AgentApi {
    pub info: proto::NodeInfo,
    pub runtime: Arc<Runtime>,
    pub management: PluginAdmin,
    pub packages: Option<crate::package_maintenance::Packages>,
    pub file_endpoint: String,
}

#[tonic::async_trait]
impl Backend for AgentApi {
    fn node_info(&self) -> Result<proto::NodeInfo, Status> {
        Ok(self.info.clone())
    }

    fn plugin_management(&self) -> Option<&dyn gsm_node_api::PluginManagement> {
        Some(&self.management)
    }

    fn task_management(&self) -> Option<&dyn TaskManagement> {
        Some(self)
    }

    fn terminal(&self) -> Option<&dyn gsm_node_api::Terminal> {
        Some(self)
    }

    fn resources(&self) -> Option<&dyn gsm_node_api::Resources> {
        Some(self)
    }

    fn file_transfer(&self) -> Option<&dyn gsm_node_api::FileTransfer> {
        Some(self)
    }

    fn package_maintenance(&self) -> Option<&dyn gsm_node_api::PackageMaintenance> {
        self.packages.as_ref().map(|packages| packages as _)
    }

    async fn capabilities(&self) -> Result<proto::CapabilityList, Status> {
        use gsm_plugin_sdk::StreamMethod;
        let transfers = self
            .file_transfer()
            .is_some_and(|transfer| transfer.ready());
        Ok(proto::CapabilityList {
            plugins: self
                .runtime
                .status()
                .plugins
                .into_iter()
                .filter_map(|item| {
                    Some(proto::Capability {
                        plugin_id: item.plugin_id,
                        plugin_version: item.plugin_version,
                        generation: item.generation?,
                        actions: item
                            .actions
                            .into_iter()
                            .map(|action| proto::Action {
                                asynchronous: item.async_actions.contains(&action.name),
                                cooperative_cancel: item.cooperative_actions.contains(&action.name),
                                name: action.name,
                                input_schema: Some(to_struct(action.input_schema)),
                                output_schema: Some(to_struct(action.output_schema)),
                            })
                            .collect(),
                        streaming_methods: item
                            .streaming_methods
                            .into_iter()
                            .filter(|method| *method != StreamMethod::FileTransfer || transfers)
                            .map(|method| method.path().to_string())
                            .collect(),
                    })
                })
                .collect(),
        })
    }

    async fn invoke(&self, request: proto::InvokeRequest) -> Result<proto::InvokeReply, Status> {
        if !valid_identifier(&request.request_id)
            || !valid_identifier(&request.plugin_id)
            || !valid_identifier(&request.action)
        {
            return Err(Status::invalid_argument(
                "invalid request id, plugin id, or action format",
            ));
        }
        let input = from_struct(request.input.unwrap_or_default()).ok_or_else(|| {
            Status::invalid_argument("input must contain finite Protobuf Struct values")
        })?;
        // 先识别已持久化的提交；路由退役或变为同步也不应触发重放。
        if let Some(task) = self
            .runtime
            .submit_if_async(
                &request.plugin_id,
                &request.action,
                &request.request_id,
                &input,
            )
            .await
            .map_err(task_error_status)?
        {
            return Ok(task_invoke_reply(task));
        }
        let (plugin_version, generation, output) = self
            .runtime
            .invoke(
                &request.plugin_id,
                request.action,
                request.request_id.clone(),
                input,
            )
            .await
            .map_err(to_status)?;
        Ok(proto::InvokeReply {
            request_id: request.request_id,
            plugin_version,
            generation,
            output: Some(to_struct(output)),
            task: None,
        })
    }
}

#[tonic::async_trait]
impl TaskManagement for AgentApi {
    async fn get_task(&self, request: proto::GetTaskRequest) -> Result<proto::TaskStatus, Status> {
        use proto::get_task_request::Lookup;

        let store = self.runtime.task_store();
        let snapshot = match request.lookup {
            Some(Lookup::TaskId(task_id)) => store.get(task_id, None).await,
            Some(Lookup::SubmissionKey(key)) => {
                store
                    .get_by_key(key.plugin_id, key.action, key.request_id)
                    .await
            }
            None => return Err(Status::invalid_argument("请指定任务 ID 或提交键")),
        };
        snapshot
            .map(|snapshot| {
                let progress =
                    self.runtime
                        .task_progress
                        .get(&snapshot)
                        .map(|sample| proto::TaskProgress {
                            phase: sample.phase,
                            bytes_transferred: sample.bytes_transferred,
                            total_bytes: sample.total_bytes,
                            bytes_per_second: sample.bytes_per_second,
                        });
                proto::TaskStatus {
                    progress,
                    ..task_status(snapshot)
                }
            })
            .map_err(task_error_status)
    }

    async fn cancel_task(
        &self,
        request: proto::CancelTaskRequest,
    ) -> Result<proto::TaskStatus, Status> {
        self.runtime
            .task_store()
            .cancel(request.task_id, None)
            .await
            .map(task_status)
            .map_err(task_error_status)
    }
}

fn task_invoke_reply(snapshot: TaskSnapshot) -> proto::InvokeReply {
    let state = match snapshot.state {
        TaskState::Queued => "queued",
        TaskState::Running => "running",
        TaskState::Succeeded => "succeeded",
        TaskState::Failed => "failed",
        TaskState::OutcomeUnknown => "outcomeUnknown",
        TaskState::Cancelled => "cancelled",
    };
    let task = task_status(snapshot);
    let output = Object::from_iter([
        ("taskId".to_owned(), Value::String(task.task_id.clone())),
        ("state".to_owned(), Value::String(state.to_owned())),
    ]);
    proto::InvokeReply {
        request_id: task.request_id.clone(),
        plugin_version: task.plugin_version.clone(),
        generation: task.generation.unwrap_or_default(),
        output: Some(to_struct(output)),
        task: Some(task),
    }
}

pub(crate) fn task_status(snapshot: TaskSnapshot) -> proto::TaskStatus {
    let state = match snapshot.state {
        TaskState::Queued => proto::TaskState::Queued,
        TaskState::Running => proto::TaskState::Running,
        TaskState::Succeeded => proto::TaskState::Succeeded,
        TaskState::Failed => proto::TaskState::Failed,
        TaskState::OutcomeUnknown => proto::TaskState::OutcomeUnknown,
        TaskState::Cancelled => proto::TaskState::Cancelled,
    };
    proto::TaskStatus {
        task_id: snapshot.task_id,
        plugin_id: snapshot.plugin_id,
        action: snapshot.action,
        request_id: snapshot.request_id,
        state: state as i32,
        created_at_ms: snapshot.created_at_ms,
        updated_at_ms: snapshot.updated_at_ms,
        plugin_version: snapshot.plugin_version,
        generation: snapshot.generation,
        output: snapshot.output.map(to_struct),
        error: snapshot.error,
        progress: None,
        cancellation_requested: snapshot.cancellation_requested,
    }
}

pub(crate) fn task_error_status(error: TaskError) -> Status {
    match error.code {
        TaskErrorCode::InvalidArgument => Status::invalid_argument(error.message),
        TaskErrorCode::NotFound => Status::not_found(error.message),
        TaskErrorCode::Conflict => Status::already_exists(error.message),
        TaskErrorCode::FailedPrecondition => Status::failed_precondition(error.message),
        TaskErrorCode::ResourceExhausted => Status::resource_exhausted(error.message),
        TaskErrorCode::Unavailable => Status::unavailable(error.message),
        TaskErrorCode::Internal => Status::internal(error.message),
    }
}

fn to_status(error: RouteError) -> Status {
    match error {
        RouteError::Missing => Status::not_found("plugin or action not found"),
        RouteError::Invoke(InvokeError::Unavailable) => {
            Status::unavailable("plugin is not ready; call not dispatched")
        }
        RouteError::Invoke(InvokeError::Unknown) => {
            Status::aborted("worker disconnected after dispatch; result unknown, not retried")
        }
        RouteError::Invoke(InvokeError::Cancelled) => Status::cancelled("任务已取消"),
        RouteError::Invoke(InvokeError::Busy) => {
            Status::resource_exhausted("worker call budget exhausted; call not dispatched")
        }
        RouteError::Invoke(InvokeError::Worker(code, message)) => match code {
            CallCode::InvalidArgument => Status::invalid_argument(message),
            CallCode::NotFound => Status::not_found(message),
            CallCode::ResourceExhausted => Status::resource_exhausted(message),
            CallCode::Unavailable => Status::unavailable(message),
            CallCode::OutcomeUnknown => Status::aborted(message),
            CallCode::Cancelled => Status::internal("未请求取消的调用收到了取消回执"),
            CallCode::Internal => Status::internal(message),
        },
    }
}

pub fn to_struct(input: Object) -> Struct {
    Struct {
        fields: input
            .into_iter()
            .map(|(key, value)| (key, to_proto(value)))
            .collect(),
    }
}

fn to_proto(value: Value) -> ProtoValue {
    ProtoValue {
        kind: Some(match value {
            Value::Null => Kind::NullValue(0),
            Value::Bool(value) => Kind::BoolValue(value),
            Value::Number(value) => Kind::NumberValue(value.as_f64().unwrap_or(0.0)),
            Value::String(value) => Kind::StringValue(value),
            Value::Array(values) => Kind::ListValue(ListValue {
                values: values.into_iter().map(to_proto).collect(),
            }),
            Value::Object(object) => Kind::StructValue(to_struct(object)),
        }),
    }
}

pub fn from_struct(input: Struct) -> Option<Object> {
    input
        .fields
        .into_iter()
        .map(|(key, value)| Some((key, from_proto(value)?)))
        .collect()
}

fn from_proto(value: ProtoValue) -> Option<Value> {
    Some(match value.kind? {
        Kind::NullValue(0) => Value::Null,
        Kind::NullValue(_) => return None,
        Kind::BoolValue(value) => Value::Bool(value),
        Kind::NumberValue(value) => Value::Number(Number::from_f64(value)?),
        Kind::StringValue(value) => Value::String(value),
        Kind::ListValue(list) => Value::Array(
            list.values
                .into_iter()
                .map(from_proto)
                .collect::<Option<_>>()?,
        ),
        Kind::StructValue(object) => Value::Object(from_struct(object)?),
    })
}
