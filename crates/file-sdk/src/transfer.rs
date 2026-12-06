use crate::wire::{WriteCommit, WriteReady};
use crate::{Entry, decode, encode, event, finish, protocol, reply, uncertain_if_unavailable};
use gsm_plugin_sdk::{BridgeError, BridgeMessage, BridgeStream};

#[must_use = "应读取到成功关闭以确认文件读取完成"]
pub struct FileReader {
    pub metadata: Entry,
    stream: BridgeStream,
}

impl FileReader {
    pub(crate) async fn start(mut stream: BridgeStream) -> Result<Self, BridgeError> {
        let metadata = decode(event(&mut stream).await?)?;
        Ok(Self { metadata, stream })
    }

    /// 只有成功 Close 才表示读取完成；收到 EOF 是协议错误。
    pub async fn next_chunk(&mut self) -> Result<Option<Vec<u8>>, BridgeError> {
        match self.stream.recv().await? {
            Some(BridgeMessage::Data(data)) => Ok(Some(data)),
            None => Ok(None),
            Some(_) => {
                let error = protocol("文件读流收到非数据事件");
                let _ = self.stream.close(Some(error.clone())).await;
                Err(error)
            }
        }
    }
}

#[must_use = "应显式提交写入，或等待提供方确认中止"]
pub struct FileWriter {
    stream: BridgeStream,
    failed: bool,
}

impl FileWriter {
    pub(crate) async fn start(mut stream: BridgeStream) -> Result<Self, BridgeError> {
        let ready: WriteReady = decode(event(&mut stream).await?)?;
        if !ready.ready {
            return Err(protocol("提供方没有确认文件写入就绪"));
        }
        Ok(Self {
            stream,
            failed: false,
        })
    }

    /// 发送单个非空块，块上限为 Bridge 的 `MAX_BRIDGE_DATA`，等待背压信用。
    pub async fn write_chunk(&mut self, data: Vec<u8>) -> Result<(), BridgeError> {
        if self.failed {
            return Err(BridgeError::new(
                "invalidArgument",
                "先前文件块发送失败；请中止写入",
            ));
        }
        // 如果调用方取消仍在等待信用的 future，也不能提交缺少该块的文件。
        self.failed = true;
        match self.stream.send_data(data).await {
            Ok(()) => {
                self.failed = false;
                Ok(())
            }
            Err(error) if error.code == "unavailable" => {
                // 若提供方先关闭，读取已排队的真实拒绝原因。
                match finish(&mut self.stream).await {
                    Err(receipt) => Err(receipt),
                    Ok(()) => Err(protocol("提供方在接收文件块前关闭了写入流")),
                }
            }
            Err(error) => Err(error),
        }
    }

    /// 暂停发送时可并行等待提供方提前终止，例如 Worker 热换或授权撤销。
    /// 该方法不会提交或中止；正常写入必须由调用方显式提交或中止。
    pub async fn interrupted(&mut self) -> BridgeError {
        let error = match finish(&mut self.stream).await {
            Err(error) => error,
            Ok(()) => protocol("提供方在收到提交或中止意图前关闭了写入流"),
        };
        self.failed = true;
        error
    }

    /// 发送提交意图后不重试。丢失提交回执时返回 `outcomeUnknown`。
    pub async fn commit(mut self) -> Result<Entry, BridgeError> {
        if self.failed {
            return Err(BridgeError::new(
                "invalidArgument",
                "文件块发送未完成，不能提交",
            ));
        }
        let intent = encode(WriteCommit { commit: true })?;
        if let Err(error) = self.stream.send_event(intent).await {
            // 本地没有成功入队，不能把此写入当作已提交。
            if error.code == "unavailable" {
                return match finish(&mut self.stream).await {
                    Err(receipt) => Err(receipt),
                    Ok(()) => Err(protocol("提供方在接收提交意图前关闭了写入流")),
                };
            }
            return Err(error);
        }
        reply(&mut self.stream)
            .await
            .map_err(uncertain_if_unavailable)
    }

    /// 等待显式中止的成功 Close；丢弃对象只能请求关闭，不能确认暂存已清理。
    pub async fn abort(mut self) -> Result<(), BridgeError> {
        let intent = encode(WriteCommit { commit: false })?;
        if let Err(error) = self.stream.send_event(intent).await {
            if error.code == "unavailable" {
                return match finish(&mut self.stream).await {
                    Err(receipt) => Err(receipt),
                    Ok(()) => Err(protocol("提供方在接收中止意图前关闭了写入流")),
                };
            }
            return Err(error);
        }
        finish(&mut self.stream).await
    }
}
