mod hardware;
#[cfg(any(target_os = "linux", test))]
mod linux;
mod sample;
#[cfg(test)]
mod tests;
#[cfg(windows)]
mod windows;

use anyhow::{Context, Result};
use gsm_plugin_sdk::{Action, Call, CallError, Object, serve};
#[cfg(target_os = "linux")]
use linux as platform;
use serde_json::{Value, json};
use std::{
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};
use tokio::sync::watch;
use uuid::Uuid;
#[cfg(windows)]
use windows as platform;

const ACTION: &str = "node.resources.get";
const INTERVAL: Duration = Duration::from_secs(2);

fn action() -> Action {
    let bytes = json!({"type":["string","null"],"pattern":"^[0-9]+$"});
    let usage = json!({"type":["number","null"],"minimum":0,"maximum":100});
    let text = json!({"type":["string","null"]});
    let speed = json!({"type":["integer","null"],"minimum":1});
    let input = json!({"type":"object","properties":{},"additionalProperties":false});
    let output = json!({"type":"object","required":["sampleGeneration","sequence","ageMs","state"],"properties":{
        "sampleGeneration":{"type":"string"}, "sequence":{"type":"string","pattern":"^[0-9]+$"},
        "ageMs":{"type":["integer","null"],"minimum":0},"state":{"enum":["waiting","sampled"]},
        "cpu":{"type":"object","properties":{"model":text,"usagePercent":usage,
            "cores":{"type":"array","items":{"type":"object","properties":{"id":{"type":"string"},"usagePercent":usage}}}}},
        "memory":{"type":"object","properties":{"totalBytes":bytes,"availableBytes":bytes,"usedBytes":bytes,
            "modules":{"type":["array","null"],"items":{"type":"object","properties":{
                "partNumber":text,"type":text,"capacityBytes":bytes,"speedMTs":speed,"configuredSpeedMTs":speed}}}}},
        "network":{"type":"object","properties":{"receiveBytesPerSecond":bytes,"sendBytesPerSecond":bytes}},
        "disk":{"type":"object","properties":{"readBytesPerSecond":bytes,"writeBytesPerSecond":bytes}},
        "issues":{"type":"array","items":{"type":"string"}}
    }});
    Action {
        name: ACTION.into(),
        input_schema: input.as_object().unwrap().clone(),
        output_schema: output.as_object().unwrap().clone(),
    }
}

struct Latest {
    at: Option<Instant>,
    value: Value,
}

impl Latest {
    fn waiting() -> Self {
        Self {
            at: None,
            value: json!({"state":"waiting", "sampleGeneration":Uuid::new_v4().to_string(), "sequence":"0"}),
        }
    }

    fn invoke(&self, call: Call) -> Result<Object, CallError> {
        if call.action != ACTION {
            return Err(CallError::unknown_action());
        }
        if !call.input.is_empty() {
            return Err(CallError::invalid(
                "节点资源查询只接受空对象，请去掉参数后重试",
            ));
        }
        let mut output = self.value.as_object().unwrap().clone();
        output.insert(
            "ageMs".into(),
            json!(self.at.map(|t| t.elapsed().as_millis() as u64)),
        );
        Ok(output)
    }
}

fn collect(tx: watch::Sender<Latest>, stop: mpsc::Receiver<()>) {
    let generation = tx.borrow().value["sampleGeneration"].clone();
    let hw = platform::inventory();
    let mut previous = None;
    let mut last = Instant::now();
    for sequence in 1u64.. {
        let at = Instant::now();
        let reading = platform::read();
        let mut value = sample::snapshot(&hw, previous.as_ref(), &reading, at.duration_since(last));
        value["state"] = json!("sampled");
        value["sampleGeneration"] = generation.clone();
        value["sequence"] = json!(sequence.to_string());
        if tx
            .send(Latest {
                at: Some(at),
                value,
            })
            .is_err()
        {
            break;
        }
        last = at;
        previous = Some(reading);
        if !matches!(
            stop.recv_timeout(INTERVAL.saturating_sub(at.elapsed())),
            Err(mpsc::RecvTimeoutError::Timeout)
        ) {
            break;
        }
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let (tx, rx) = watch::channel(Latest::waiting());
    let (stop, shutdown) = mpsc::channel();
    // 只维护一个随 Worker 生灭的采样器。同步查询不做系统 I/O，也不启动新任务。
    let sampler = thread::Builder::new()
        .name("node-monitor".into())
        .spawn(move || collect(tx, shutdown))
        .context("无法启动节点采样线程，请检查系统资源后重试")?;
    let result = serve(
        "node.monitor",
        env!("CARGO_PKG_VERSION"),
        vec![action()],
        move |call| std::future::ready(rx.borrow().invoke(call)),
    )
    .await;
    drop(stop);
    sampler
        .join()
        .map_err(|_| anyhow::anyhow!("节点采样线程异常退出，请重载插件后重试"))?;
    result
}
