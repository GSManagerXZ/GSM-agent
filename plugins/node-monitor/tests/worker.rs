use anyhow::{Context, Result, ensure};
use gsm_plugin_sdk::{CallCode, WorkerFrame, read_frame, write_frame};
use serde_json::json;
use std::{process::Stdio, time::Duration};
use tokio::{process::Command, time::timeout};

async fn worker() -> Result<String> {
    let mut child = Command::new(env!("CARGO_BIN_EXE_gsm-plugin-node-monitor"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()?;
    let mut input = child.stdin.take().unwrap();
    let mut output = child.stdout.take().unwrap();
    write_frame(&mut input, &json!({"type":"hello","ipcMajor":1})).await?;
    let Some(WorkerFrame::Ready {
        plugin_id,
        version,
        actions,
        async_actions,
        ..
    }) = read_frame(&mut output).await?
    else {
        anyhow::bail!("监控 Worker 未就绪");
    };
    assert_eq!(plugin_id, "node.monitor");
    assert_eq!(version, env!("CARGO_PKG_VERSION"));
    assert!(async_actions.is_empty());
    assert_eq!(actions.len(), 1);
    assert_eq!(actions[0].name, "node.resources.get");
    let mut generation = String::new();
    for sequence in 1..=3 {
        let params = if sequence == 2 {
            json!({"nodeId":"other"})
        } else {
            json!({})
        };
        let request = json!({"type":"call","sequence":sequence,"requestId":sequence.to_string(),"action":actions[0].name,"input":params});
        write_frame(&mut input, &request).await?;
        match read_frame(&mut output).await? {
            Some(WorkerFrame::Result {
                sequence: id,
                output,
                ..
            }) if sequence != 2 && id == sequence => {
                let current = output["sampleGeneration"]
                    .as_str()
                    .context("缺少采样代次")?;
                ensure!(!current.is_empty(), "采样代次为空");
                if sequence == 1 {
                    generation = current.into();
                } else {
                    assert_eq!(generation, current);
                }
                assert!(output["sequence"].as_str().unwrap().parse::<u64>().is_ok());
                assert!(output.contains_key("ageMs"));
            }
            Some(WorkerFrame::Error {
                sequence: 2,
                code: CallCode::InvalidArgument,
                ..
            }) if sequence == 2 => (),
            _ => anyhow::bail!("监控 Worker 回执与查询不匹配"),
        }
    }
    write_frame(&mut input, &json!({"type":"shutdown"})).await?;
    drop(input);
    ensure!(child.wait().await?.success(), "监控 Worker 未正常退出");
    Ok(generation)
}

#[tokio::test]
async fn discovery_read_shutdown_and_independent_workers() -> Result<()> {
    let (first, second) = timeout(Duration::from_secs(10), async {
        tokio::try_join!(worker(), worker())
    })
    .await??;
    assert_ne!(first, second);
    Ok(())
}
