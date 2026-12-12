use crate::challenge::Secret;
use anyhow::{Context, Result, ensure};
use gsm_plugin_sdk::{BridgeClient, BridgeMessage, BridgeReceiver, BridgeSender, Object};
use gsm_steam_maintenance::protocol::{
    DOCKER, HELPER, HelperControl, HelperEvent, RunRequest, VERSION,
};
use serde::{Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use std::time::Duration;
use uuid::Uuid;
use zeroize::Zeroizing;

const BRIDGE_LIMIT: Duration = Duration::from_secs(20);

pub(crate) async fn preflight(bridge: &BridgeClient) -> Result<Object> {
    let mut stream = bridge
        .open(DOCKER, HELPER, VERSION, "preflight", Object::new())
        .await?;
    match tokio::time::timeout(BRIDGE_LIMIT, stream.recv()).await?? {
        Some(BridgeMessage::Event(result)) => Ok(result),
        _ => anyhow::bail!("未取得本节点 Steam 镜像检查回执"),
    }
}

pub(crate) struct Run {
    bridge: BridgeClient,
    nonce: Uuid,
    sender: BridgeSender,
    receiver: BridgeReceiver,
    started: bool,
    exit: Option<i32>,
    cleaned: bool,
}

impl Run {
    pub(crate) async fn start(bridge: &BridgeClient, request: &RunRequest) -> Result<Self> {
        ensure!(request.validate(), "Steam helper 请求不完整");
        let stream = bridge
            .open(DOCKER, HELPER, VERSION, "run", object(request)?)
            .await?;
        let (sender, receiver) = stream.split();
        Ok(Self {
            bridge: bridge.clone(),
            nonce: request.nonce,
            sender,
            receiver,
            started: false,
            exit: None,
            cleaned: false,
        })
    }

    pub(crate) async fn read(&mut self) -> Result<Option<Zeroizing<Vec<u8>>>> {
        if self.cleaned {
            return Ok(None);
        }
        loop {
            match self.receiver.recv().await? {
                Some(BridgeMessage::Data(bytes)) => {
                    let bytes = Zeroizing::new(bytes);
                    ensure!(
                        self.started && self.exit.is_none(),
                        "Steam helper 在不正确的运行阶段返回输出"
                    );
                    return Ok(Some(bytes));
                }
                Some(BridgeMessage::Event(payload)) => match event::<HelperEvent>(payload)? {
                    HelperEvent::Started if !self.started => self.started = true,
                    HelperEvent::Exited { code } if self.started && self.exit.is_none() => {
                        self.exit = Some(code)
                    }
                    HelperEvent::Cleaned if self.exit.is_some() => {
                        self.cleaned = true;
                        return Ok(None);
                    }
                    _ => anyhow::bail!("Steam helper 进度回执与当前操作不符"),
                },
                _ => anyhow::bail!("Steam helper 连接中断，未确认原容器退出和清理"),
            }
        }
    }

    pub(crate) async fn write_secret(&mut self, secret: Secret) -> Result<()> {
        ensure!(
            self.started && self.exit.is_none(),
            "Steam helper 不再接受输入"
        );
        let mut bytes = Vec::with_capacity(secret.len() + 1);
        bytes.extend_from_slice(secret.as_bytes());
        drop(secret);
        bytes.push(b'\n');
        self.sender.send_data(bytes).await?;
        Ok(())
    }

    pub(crate) async fn wait(&mut self) -> Result<i32> {
        ensure!(self.cleaned, "Steam helper 尚未确认清理");
        self.exit.context("Steam helper 没有可信退出码")
    }

    pub(crate) async fn stop(&mut self) -> Result<()> {
        if self.cleaned {
            return Ok(());
        }
        if self
            .sender
            .send_event(object(&HelperControl::Cancel)?)
            .await
            .is_ok()
        {
            loop {
                match self.read().await {
                    Ok(Some(_)) => (),
                    Ok(None) => return Ok(()),
                    Err(_) => break,
                }
            }
        }
        // 只核对原 nonce，不能使用 run 再创建一个 helper。
        let mut stream = self
            .bridge
            .open(
                DOCKER,
                HELPER,
                VERSION,
                "reconcile",
                object(&json!({"nonce":self.nonce}))?,
            )
            .await?;
        let Some(BridgeMessage::Event(result)) = stream.recv().await? else {
            anyhow::bail!("未取得原 Steam helper 清理回执")
        };
        ensure!(
            event::<HelperEvent>(result)? == HelperEvent::Cleaned,
            "原 Steam helper 状态未知；未重放"
        );
        self.cleaned = true;
        Ok(())
    }
}

pub(crate) fn object(value: &impl Serialize) -> Result<Object> {
    let Value::Object(value) = serde_json::to_value(value)? else {
        anyhow::bail!("Steam 桥接消息必须为对象")
    };
    Ok(value)
}

fn event<T: DeserializeOwned>(value: Object) -> Result<T> {
    serde_json::from_value(Value::Object(value))
        .map_err(|_| anyhow::anyhow!("Steam helper 回执格式无效"))
}
