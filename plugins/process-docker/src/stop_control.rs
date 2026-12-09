//! 强停只递交给仍持有容器操作锁的原停止任务，不从另一路重查并发信号。
use crate::model::Fault;
use std::sync::Mutex;
use tokio::sync::oneshot;
use uuid::Uuid;

pub(super) type Reply = oneshot::Sender<Result<(), Fault>>;

#[derive(Default)]
pub struct StopControl(Mutex<Option<Slot>>);
struct Slot {
    target: (Uuid, Uuid),
    sender: Option<oneshot::Sender<Reply>>,
}

pub(super) struct Waiting<'a> {
    control: &'a StopControl,
    pub(super) receiver: oneshot::Receiver<Reply>,
}
impl Waiting<'_> {
    pub(super) fn close(&mut self) {
        self.receiver.close();
        if let Ok(request) = self.receiver.try_recv() {
            let _ = request.send(Err(Fault::missing("原正常停止等待已结束，未派发强停")));
        }
    }
}
impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        self.control.0.lock().unwrap().take();
    }
}

impl StopControl {
    pub(super) fn open(&self, instance: Uuid, run: Uuid) -> Result<Waiting<'_>, Fault> {
        let mut slot = self.0.lock().unwrap();
        if slot.is_some() {
            return Err(Fault::internal("原停止任务的强停控制尚未关闭"));
        }
        let (sender, receiver) = oneshot::channel();
        *slot = Some(Slot {
            target: (instance, run),
            sender: Some(sender),
        });
        Ok(Waiting {
            control: self,
            receiver,
        })
    }

    pub(super) async fn request(&self, instance: Uuid, run: Uuid) -> Result<(), Fault> {
        let sender = {
            let mut slot = self.0.lock().unwrap();
            slot.as_mut()
                .filter(|slot| slot.target == (instance, run))
                .ok_or_else(|| Fault::missing("指定运行代次没有正在等待的停止任务"))?
                .sender
                .take()
                .ok_or_else(|| Fault::unavailable("该运行代次已有强停请求，请查询原停止任务"))?
        };
        let (reply, result) = oneshot::channel();
        sender
            .send(reply)
            .map_err(|_| Fault::missing("原停止任务已结束，未执行强停"))?;
        result
            .await
            .map_err(|_| Fault::unknown("强停结果未确认，请查询原停止任务，不要重新提交"))?
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn only_exact_waiting_run_can_claim_control_once() {
        let control = StopControl::default();
        let (instance, run) = (Uuid::new_v4(), Uuid::new_v4());
        let mut waiting = control.open(instance, run).unwrap();
        assert!(control.request(instance, Uuid::new_v4()).await.is_err());
        assert!(control.request(Uuid::new_v4(), run).await.is_err());
        let (result, ()) = tokio::join!(control.request(instance, run), async {
            let reply = (&mut waiting.receiver).await.unwrap();
            assert!(control.request(instance, run).await.is_err());
            reply.send(Ok(())).unwrap();
        });
        assert!(result.is_ok());
        drop(waiting);
        assert!(control.request(instance, run).await.is_err());
        assert!(control.open(instance, Uuid::new_v4()).is_ok());
    }
}
