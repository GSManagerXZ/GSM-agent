use std::sync::Arc;
use tokio::sync::watch;

/// 仅存在于一个已领取的执行实例中，不跨释放、重新领取或节点重启。
#[derive(Clone, Debug)]
pub(crate) struct Cancellation {
    pub(crate) task_id: String,
    pub(crate) generation: u64,
    requested: Arc<watch::Sender<bool>>,
}

impl Cancellation {
    pub(crate) fn new(task_id: String, generation: u64) -> Self {
        Self {
            task_id,
            generation,
            requested: Arc::new(watch::channel(false).0),
        }
    }

    pub(crate) fn request(&self) {
        self.requested
            .send_if_modified(|requested| !std::mem::replace(requested, true));
    }

    pub(crate) fn requested(&self) -> bool {
        *self.requested.borrow()
    }

    pub(crate) async fn wait(&self) {
        let _ = self
            .requested
            .subscribe()
            .wait_for(|requested| *requested)
            .await;
    }
}
