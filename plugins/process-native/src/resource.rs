use crate::{
    activation::Link,
    wire::{Command, Fault},
};
use gsm_plugin_sdk::{
    CallCode, StreamCode, StreamError, StreamPeer,
    resource::{ResourceQuery, ResourceSample},
};
use std::time::Duration;
use uuid::Uuid;

const READ_DEADLINE: Duration = Duration::from_secs(2);
const SAMPLE_INTERVAL: Duration = Duration::from_secs(1);

pub fn target(query: &ResourceQuery) -> Result<(Uuid, Uuid), Fault> {
    fn uuid(value: &str, field: &str) -> Result<Uuid, Fault> {
        Uuid::parse_str(value)
            .ok()
            .filter(|id| !id.is_nil())
            .ok_or_else(|| Fault::invalid(format!("{field} 必须为非空 UUID")))
    }
    Ok((
        uuid(&query.instance_id, "instanceId")?,
        uuid(&query.run_id, "runId")?,
    ))
}

pub async fn sample(link: &Link, query: ResourceQuery) -> Result<ResourceSample, Fault> {
    target(&query)?;
    if !link.supports_resources() {
        return Err(Fault::unavailable(
            "现有原生 Runner 不支持当前资源协议；排空后重新加载插件",
        ));
    }
    let value = link
        .request(Command::ResourceSample { query }, READ_DEADLINE)
        .await
        .map_err(|error| {
            Fault::unavailable(format!("无法读取原生 Runner 资源样本：{}", error.source))
        })??;
    let sample: ResourceSample = serde_json::from_value(value).map_err(Fault::internal)?;
    sample.validate().map_err(Fault::internal)?;
    Ok(sample)
}

pub async fn serve(link: Link, payload: Vec<u8>, peer: StreamPeer) -> Result<(), StreamError> {
    let query: ResourceQuery = serde_json::from_slice(&payload)
        .map_err(|error| stream_fault(Fault::invalid(format!("资源订阅参数错误：{error}"))))?;
    let (mut incoming, mut outgoing) = peer.split();
    let report = async {
        let mut sent = false;
        loop {
            let value = match sample(&link, query.clone()).await {
                Ok(value) => value,
                Err(error) if sent && matches!(error.code, CallCode::NotFound) => return Ok(()),
                Err(error) => return Err(stream_fault(error)),
            };
            outgoing
                .send(
                    serde_json::to_vec(&value)
                        .map_err(|error| stream_fault(Fault::internal(error)))?,
                )
                .await?;
            sent = true;
            // 信用背压阻塞输出时不继续读；断开仅丢弃此 Future，不持有 Runner 订阅或进程句柄。
            tokio::time::sleep(SAMPLE_INTERVAL).await;
        }
    };
    tokio::select! {
        result = report => result,
        frame = incoming.recv() => {
            if frame.is_some() {
                Err(stream_fault(Fault::invalid("资源订阅只接受首帧，不能切换运行代次")))
            } else { Ok(()) }
        }
    }
}

fn stream_fault(error: Fault) -> StreamError {
    let code = match error.code {
        CallCode::InvalidArgument => StreamCode::InvalidArgument,
        CallCode::NotFound => StreamCode::NotFound,
        CallCode::ResourceExhausted => StreamCode::ResourceExhausted,
        CallCode::Internal | CallCode::Cancelled => StreamCode::Internal,
        CallCode::Unavailable | CallCode::OutcomeUnknown => StreamCode::Unavailable,
    };
    StreamError {
        code,
        message: error.message,
    }
}
