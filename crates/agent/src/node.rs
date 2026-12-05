use crate::lifecycle::{RouteError, Runtime};
use crate::plugin_management::PluginAdmin;
use crate::store::valid_identifier;
use crate::worker::InvokeError;
use gsm_node_api::{Backend, proto};
use gsm_plugin_sdk::{CallCode, Object};
use prost_types::{ListValue, Struct, Value as ProtoValue, value::Kind};
use serde_json::{Number, Value};
use std::sync::Arc;
use tonic::Status;

pub struct AgentApi {
    pub info: proto::NodeInfo,
    pub runtime: Arc<Runtime>,
    pub management: PluginAdmin,
}

#[tonic::async_trait]
impl Backend for AgentApi {
    fn node_info(&self) -> Result<proto::NodeInfo, Status> {
        Ok(self.info.clone())
    }

    fn plugin_management(&self) -> Option<&dyn gsm_node_api::PluginManagement> {
        Some(&self.management)
    }

    async fn capabilities(&self) -> Result<proto::CapabilityList, Status> {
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
                                name: action.name,
                                input_schema: Some(to_struct(action.input_schema)),
                                output_schema: Some(to_struct(action.output_schema)),
                            })
                            .collect(),
                        streaming_methods: vec![],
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
        })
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
        RouteError::Invoke(InvokeError::Busy) => {
            Status::resource_exhausted("worker call budget exhausted; call not dispatched")
        }
        RouteError::Invoke(InvokeError::Worker(code, message)) => match code {
            CallCode::InvalidArgument => Status::invalid_argument(message),
            CallCode::NotFound => Status::not_found(message),
            CallCode::ResourceExhausted => Status::resource_exhausted(message),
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
