use super::AgentApi;
use crate::{lifecycle::StreamRouteError, store::valid_identifier};
use gsm_node_api::{ResourceEvents, Resources, proto};
use gsm_plugin_sdk::{
    StreamCode, StreamError, StreamMethod,
    resource::{ResourceQuery, ResourceSample},
};
use std::time::Duration;
use tokio::time::timeout;
use tonic::Status;

const OPEN_TIMEOUT: Duration = Duration::from_secs(8);
const SAMPLE_TIMEOUT: Duration = Duration::from_secs(15);

#[tonic::async_trait]
impl Resources for AgentApi {
    async fn watch(&self, request: proto::ResourceWatchRequest) -> Result<ResourceEvents, Status> {
        let (provider, run, query) = subscription(request)?;
        let payload =
            serde_json::to_vec(&query).map_err(|_| Status::internal("无法编码资源订阅"))?;
        let opened = self
            .runtime
            .open_stream(&provider, StreamMethod::ResourceWatch, payload)
            .map_err(|error| match error {
                StreamRouteError::Unsupported => Status::unimplemented("节点没有就绪的资源提供方"),
                StreamRouteError::UnknownProvider => {
                    Status::not_found("资源提供方不存在或不支持订阅")
                }
                StreamRouteError::Worker(error) => stream_status(error),
            })?;
        let (controls, mut events) = timeout(OPEN_TIMEOUT, opened.split())
            .await
            .map_err(|_| Status::deadline_exceeded("等待 Worker 接收资源订阅超时"))?
            .map_err(stream_status)?;
        // 拉取网络流时才授予下一帧额度，无另一个积压历史样本的队列。销毁返回流即可撤订阅。
        Ok(Box::pin(async_stream::try_stream! {
            let _controls = controls;
            while let Some(payload) = timeout(SAMPLE_TIMEOUT, events.next())
                .await
                .map_err(|_| Status::deadline_exceeded("等待资源样本超时，可重新订阅原运行"))?
                .map_err(stream_status)?
            {
                yield decode(&payload, &run)?;
            }
        }))
    }
}

fn subscription(
    request: proto::ResourceWatchRequest,
) -> Result<(String, proto::RunRef, ResourceQuery), Status> {
    let run = request
        .run
        .ok_or_else(|| Status::invalid_argument("资源订阅必须指定运行标识"))?;
    if !valid_identifier(&request.plugin_id)
        || !valid_identifier(&run.instance_id)
        || !valid_identifier(&run.run_id)
    {
        return Err(Status::invalid_argument(
            "资源订阅的提供方、实例或运行标识无效",
        ));
    }
    let query = ResourceQuery {
        instance_id: run.instance_id.clone(),
        run_id: run.run_id.clone(),
    };
    Ok((request.plugin_id, run, query))
}

fn decode(payload: &[u8], run: &proto::RunRef) -> Result<proto::ResourceReading, Status> {
    let sample: ResourceSample = serde_json::from_slice(payload)
        .map_err(|_| Status::internal("Worker 返回了无效的资源样本"))?;
    sample.validate().map_err(Status::internal)?;
    Ok(proto::ResourceReading {
        run: Some(run.clone()),
        sampled_at_unix_ms: sample.sampled_at_unix_ms,
        cpu_percent: sample.cpu_percent,
        memory_bytes: sample.memory_bytes,
        memory_kind: sample.memory_kind,
        task_count: sample.task_count,
        task_kind: sample.task_kind,
        rx_bytes: sample.rx_bytes,
        tx_bytes: sample.tx_bytes,
        read_bytes: sample.read_bytes,
        write_bytes: sample.write_bytes,
        limits: (!sample.limits.is_empty()).then_some(proto::ResourceLimits {
            cpu_millicores: sample.limits.cpu_millicores,
            memory_bytes: sample.limits.memory_bytes,
            task_limit: sample.limits.task_limit,
        }),
    })
}

fn stream_status(error: StreamError) -> Status {
    match error.code {
        StreamCode::InvalidArgument => Status::invalid_argument(error.message),
        StreamCode::NotFound => Status::not_found(error.message),
        StreamCode::Unavailable => Status::unavailable(error.message),
        StreamCode::ResourceExhausted => Status::resource_exhausted(error.message),
        StreamCode::Internal => Status::internal(error.message),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bound_provider_and_run_required() {
        let run = proto::RunRef {
            instance_id: "instance-1".into(),
            run_id: "run-1".into(),
        };
        let request = |plugin_id: &str, run| proto::ResourceWatchRequest {
            plugin_id: plugin_id.into(),
            run,
        };
        assert!(subscription(request("process.native", None)).is_err());
        assert!(subscription(request("../native", Some(run.clone()))).is_err());
        let (provider, actual_run, query) =
            subscription(request("process.native", Some(run.clone()))).unwrap();
        assert_eq!(provider, "process.native");
        assert_eq!(actual_run, run);
        assert_eq!(query.run_id, "run-1");
    }

    #[test]
    fn worker_sample_is_checked_and_annotated_without_inventing_usage() {
        let run = proto::RunRef {
            instance_id: "instance-1".into(),
            run_id: "run-1".into(),
        };
        assert!(decode(br#"{"sampledAtUnixMs":"0"}"#, &run).is_err());
        assert!(decode(br#"{"sampledAtUnixMs":"1","cpuPercent":-1}"#, &run).is_err());
        let valid = decode(
            br#"{"sampledAtUnixMs":"1","rxBytes":"18446744073709551615"}"#,
            &run,
        )
        .unwrap();
        assert_eq!(valid.run, Some(run));
        assert_eq!(valid.rx_bytes, Some(u64::MAX));
        assert_eq!(valid.cpu_percent, None);
        assert_eq!(valid.limits, None);
    }
}
