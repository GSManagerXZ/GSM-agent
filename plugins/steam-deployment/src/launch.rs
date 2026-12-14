//! 启动准备与临时目录清理所有权的交接。
//!
//! 耗时的同步准备（复制、刷盘、建目录）放在阻塞线程；实际启动只在调用方复核取消与
//! 总预算之后进行。后台线程从不拉起进程，因此取消或截止返回后不会再出现新进程。
//!
//! 临时目录的清理责任始终只有一个持有者，由调用方守卫与准备线程在同一把锁下交接：
//! - 准备线程收尾前调用方撤离：责任移交给准备线程，它收尾后先释放产物再清理。
//! - 准备线程已收尾：产物与清理回调留在交接槽里，直到调用方显式接收才解除责任；
//!   期间调用方被直接丢弃（任务取消、SDK 关停）时由调用方守卫先释放产物再清理。
//!
//! 清理回调因此至多执行一次；正常启动后责任已解除，目录不会被提前删除。
use crate::drive::{self, BranchBudget};
use gsm_plugin_sdk::{CallCode, CallError};
use std::{
    future::Future,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};
use tokio::{task::JoinHandle, time::Instant};

type Result<T> = std::result::Result<T, CallError>;

/// 临时运行目录在本次调用结束时的清理归属。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TransientDisposition {
    /// 当前调用负责立即清理；准备线程不会再次触碰目录。
    ClearNow,
    /// 调用方已撤离，清理所有权移交给仍在运行的准备线程，调用方不得再触碰目录。
    #[cfg_attr(not(windows), allow(dead_code))]
    HandedOff,
}

/// 清理责任的当前归属；每次推进都在交接槽的锁内完成。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Owner {
    /// 准备线程仍在运行，调用方尚未撤离。
    Preparing,
    /// 调用方在准备收尾前撤离：准备线程收尾后负责清理。
    Abandoned,
    /// 准备线程已收尾，产物与清理回调留在交接槽中；调用方显式接收前责任不解除。
    Settled,
    /// 结果已被显式接收或放弃，没有任何一方再清理。
    Released,
}

/// 准备线程收尾时交出的内容；`prepared` 为 `None` 表示准备没有正常结束（panic 或未运行）。
struct Handover<P, F> {
    prepared: Option<Result<P>>,
    discard: F,
}

struct Slot<P, F> {
    owner: Owner,
    held: Option<Handover<P, F>>,
}

struct Shared<P, F> {
    /// 供准备过程在同步步骤之间查询的撤离提示；归属以 `slot.owner` 为准。
    departed: Arc<AtomicBool>,
    slot: Mutex<Slot<P, F>>,
}

impl<P, F> Shared<P, F> {
    fn lock(&self) -> std::sync::MutexGuard<'_, Slot<P, F>> {
        self.slot
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
    }
}

/// 准备线程查询调用方是否已撤离的只读视图：可克隆且析构无副作用，不会冒充调用方撤离。
#[derive(Clone)]
pub(crate) struct PrepareHandle {
    departed: Arc<AtomicBool>,
}

impl PrepareHandle {
    /// 调用方是否已经撤离；准备过程在各个同步步骤之间主动检查以及时返回。
    #[cfg_attr(not(windows), allow(dead_code))]
    pub(crate) fn is_abandoned(&self) -> bool {
        self.departed.load(Ordering::SeqCst)
    }
}

/// 准备线程一侧的交接责任：先于线程启动创建并随闭包移动，因此无论闭包正常返回、
/// panic 还是在开始前就被取消，都会完成一次交接，不会留下无人认领的目录。
struct Settler<P, F: FnOnce()> {
    shared: Arc<Shared<P, F>>,
    discard: Option<F>,
}

impl<P, F: FnOnce()> Settler<P, F> {
    /// 准备线程正常收尾。
    fn finish(mut self, prepared: Result<P>) {
        self.hand_over(Some(prepared));
    }

    fn hand_over(&mut self, prepared: Option<Result<P>>) {
        let Some(discard) = self.discard.take() else {
            return;
        };
        let mut slot = self.shared.lock();
        if slot.owner == Owner::Abandoned {
            // 调用方已撤离：这份结果不会再被任何人接收，由本线程先释放产物再清理。
            drop(slot);
            drop(prepared);
            discard();
        } else {
            // 调用方未撤离时，准备线程收尾前没有其他路径推进归属：把结果交进槽内，
            // 调用方显式接收之前责任不解除。
            slot.owner = Owner::Settled;
            slot.held = Some(Handover { prepared, discard });
        }
    }
}

impl<P, F: FnOnce()> Drop for Settler<P, F> {
    fn drop(&mut self) {
        // 准备过程 panic，或闭包尚未运行就被取消：没有产物可交，交接规则不变。
        self.hand_over(None);
    }
}

/// 调用方专属的清理责任守卫：不可克隆，只有它的析构（或显式 `abandon`）代表调用方撤离。
/// 清理责任由它一直持有到结果被显式接收。
pub(crate) struct CallerGuard<P, F: FnOnce()> {
    shared: Arc<Shared<P, F>>,
}

impl<P: Send + 'static, F: FnOnce() + Send + 'static> CallerGuard<P, F> {
    /// 在阻塞线程运行 `prepare`；返回调用方守卫与用于等待线程结束的句柄。
    fn start(
        prepare: impl FnOnce(&PrepareHandle) -> Result<P> + Send + 'static,
        discard: F,
    ) -> (Self, JoinHandle<()>) {
        let (guard, settler, handle) = Self::handover(discard);
        let task = tokio::task::spawn_blocking(move || settler.finish(prepare(&handle)));
        (guard, task)
    }
}

impl<P, F: FnOnce()> CallerGuard<P, F> {
    fn handover(discard: F) -> (Self, Settler<P, F>, PrepareHandle) {
        let departed = Arc::new(AtomicBool::new(false));
        let shared = Arc::new(Shared {
            departed: Arc::clone(&departed),
            slot: Mutex::new(Slot {
                owner: Owner::Preparing,
                held: None,
            }),
        });
        (
            Self {
                shared: Arc::clone(&shared),
            },
            Settler {
                shared,
                discard: Some(discard),
            },
            PrepareHandle { departed },
        )
    }

    /// 调用方撤离：准备未完成则把责任移交给准备线程并返回 `HandedOff`；
    /// 准备已完成则取回待接收的内容并返回 `ClearNow`。
    fn leave(&mut self) -> (TransientDisposition, Option<Handover<P, F>>) {
        self.shared.departed.store(true, Ordering::SeqCst);
        let mut slot = self.shared.lock();
        match slot.owner {
            Owner::Preparing => {
                slot.owner = Owner::Abandoned;
                (TransientDisposition::HandedOff, None)
            }
            Owner::Settled => {
                slot.owner = Owner::Released;
                (TransientDisposition::ClearNow, slot.held.take())
            }
            Owner::Abandoned => (TransientDisposition::HandedOff, None),
            Owner::Released => (TransientDisposition::ClearNow, None),
        }
    }

    /// 调用方停止等待但仍在运行（取消或到达执行截止点）。
    fn abandon(&mut self) -> TransientDisposition {
        let (disposition, unreceived) = self.leave();
        // 产物随句柄释放；目录由调用方按 `ClearNow` 自行清理，不重复执行回调。
        drop(unreceived);
        disposition
    }

    /// 调用方显式接收准备结果；此后清理责任解除，目录由调用方处置。
    fn receive(&mut self) -> Option<Result<P>> {
        let mut slot = self.shared.lock();
        slot.owner = Owner::Released;
        slot.held.take().and_then(|handover| handover.prepared)
    }
}

impl<P, F: FnOnce()> Drop for CallerGuard<P, F> {
    fn drop(&mut self) {
        // 调用方被直接丢弃（任务 future 取消、SDK 关停）时来不及调用 `abandon`：
        // 守卫析构同样完成交接。准备未完成则交给准备线程；准备已完成而结果无人接收时，
        // 先释放产物再清理，不会留下无人认领的目录。
        let (_, unreceived) = self.leave();
        if let Some(Handover { prepared, discard }) = unreceived {
            drop(prepared);
            discard();
        }
    }
}

/// 在阻塞线程完成 `prepare`，期间响应取消与总预算；返回前复核状态，再决定是否 `spawn`。
///
/// - 准备期间取消或到达执行截止点：立即返回，不启动；目录由仍在运行的准备线程清理
///   （`HandedOff`），若准备线程此刻已经收尾则由调用方清理（`ClearNow`）。
/// - 准备完成：再次复核取消与截止点，通过后才调用 `spawn`；准备失败原样返回错误。
///
/// `discard` 至多执行一次：要么由收尾时发现调用方已撤离的准备线程执行，
/// 要么由结果无人接收时被丢弃的调用方守卫执行。
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) async fn prepare_and_spawn<P, R>(
    prepare: impl FnOnce(&PrepareHandle) -> Result<P> + Send + 'static,
    discard: impl FnOnce() + Send + 'static,
    spawn: impl FnOnce(P) -> Result<R>,
    is_cancelled: impl Fn() -> bool,
    cancel: impl Future<Output = ()>,
    cancelled: impl FnOnce() -> CallError,
    budget: BranchBudget,
) -> (Result<R>, TransientDisposition)
where
    P: Send + 'static,
{
    if is_cancelled() {
        return (Err(cancelled()), TransientDisposition::ClearNow);
    }
    if budget.expired_for_run(Instant::now()) {
        return (
            Err(drive::branch_list_timeout()),
            TransientDisposition::ClearNow,
        );
    }
    let (mut guard, task) = CallerGuard::start(prepare, discard);
    match drive::until_interrupted(task, cancel, budget.run_deadline()).await {
        drive::Progress::Interrupted(reason) => {
            let disposition = guard.abandon();
            let failure = match reason {
                drive::Interrupt::Cancelled => cancelled(),
                drive::Interrupt::Expired => drive::branch_list_timeout(),
            };
            (Err(failure), disposition)
        }
        drive::Progress::Done(joined) => {
            // 准备线程已收尾：显式接收后目录归调用方处置，守卫不再清理。
            let prepared = match (joined, guard.receive()) {
                (Ok(()), Some(Ok(prepared))) => prepared,
                (Ok(()), Some(Err(failure))) => {
                    return (Err(failure), TransientDisposition::ClearNow);
                }
                _ => {
                    return (
                        Err(drive::error(
                            CallCode::Unavailable,
                            "[STEAM_START_FAILED] SteamCMD 启动准备异常中断；请重试",
                        )),
                        TransientDisposition::ClearNow,
                    );
                }
            };
            // 实际启动前复核：取消或超时后绝不再拉起进程。
            if is_cancelled() {
                drop(prepared);
                return (Err(cancelled()), TransientDisposition::ClearNow);
            }
            if budget.expired_for_run(Instant::now()) {
                drop(prepared);
                return (
                    Err(drive::branch_list_timeout()),
                    TransientDisposition::ClearNow,
                );
            }
            (spawn(prepared), TransientDisposition::ClearNow)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        sync::atomic::{AtomicBool, AtomicUsize, Ordering},
        task::{Context, Wake, Waker},
        time::Duration,
    };
    use tokio::sync::oneshot;

    /// 准备线程观察到中止前一直自旋，中止后才交出准备产物。
    fn spin_until_abandoned(handle: &PrepareHandle) -> Result<usize> {
        let mut spins = 0;
        while !handle.is_abandoned() {
            spins += 1;
            std::thread::sleep(Duration::from_millis(1));
        }
        Ok(spins)
    }

    #[tokio::test]
    async fn cancellation_during_prepare_returns_at_once_and_never_spawns() {
        let spawned = Arc::new(AtomicUsize::new(0));
        let discarded = Arc::new(AtomicUsize::new(0));
        let (cancel, signal) = oneshot::channel::<()>();
        let (done, finished) = oneshot::channel::<()>();
        let budget = BranchBudget::for_branches(Instant::now());
        let running = tokio::spawn({
            let spawned = spawned.clone();
            let discarded = discarded.clone();
            async move {
                prepare_and_spawn(
                    spin_until_abandoned,
                    move || {
                        discarded.fetch_add(1, Ordering::SeqCst);
                        let _ = done.send(());
                    },
                    |_| {
                        spawned.fetch_add(1, Ordering::SeqCst);
                        Ok(())
                    },
                    || false,
                    async {
                        let _ = signal.await;
                    },
                    || CallError {
                        code: CallCode::Cancelled,
                        message: String::new(),
                    },
                    budget,
                )
                .await
            }
        });
        tokio::task::yield_now().await;
        assert!(!running.is_finished());
        cancel.send(()).unwrap();
        let (result, disposition) = running.await.unwrap();
        assert!(matches!(result.unwrap_err().code, CallCode::Cancelled));
        assert_eq!(disposition, TransientDisposition::HandedOff);
        // 调用方返回时进程尚未启动；迟到的准备线程收尾后清理一次，仍不启动。
        assert_eq!(spawned.load(Ordering::SeqCst), 0);
        finished.await.unwrap();
        assert_eq!(discarded.load(Ordering::SeqCst), 1);
        assert_eq!(spawned.load(Ordering::SeqCst), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn run_deadline_during_prepare_returns_without_spawning_or_extra_cleanup_time() {
        let spawned = Arc::new(AtomicUsize::new(0));
        let discarded = Arc::new(AtomicUsize::new(0));
        let (done, finished) = oneshot::channel::<()>();
        let start = Instant::now();
        let budget = BranchBudget::for_branches(start);
        let running = tokio::spawn({
            let spawned = spawned.clone();
            let discarded = discarded.clone();
            async move {
                prepare_and_spawn(
                    spin_until_abandoned,
                    move || {
                        discarded.fetch_add(1, Ordering::SeqCst);
                        let _ = done.send(());
                    },
                    |_| {
                        spawned.fetch_add(1, Ordering::SeqCst);
                        Ok(())
                    },
                    || false,
                    std::future::pending(),
                    || CallError {
                        code: CallCode::Cancelled,
                        message: String::new(),
                    },
                    budget,
                )
                .await
            }
        });
        tokio::task::yield_now().await;
        tokio::time::advance(
            drive::BRANCHES_LIMIT - drive::BRANCHES_STOP_RESERVE - Duration::from_secs(1),
        )
        .await;
        tokio::task::yield_now().await;
        assert!(!running.is_finished());
        tokio::time::advance(Duration::from_secs(1)).await;
        // 准备在执行截止点被打断：返回时距入口恰好 75 秒，仍留有 15 秒停机预留。
        let (result, disposition) = running.await.unwrap();
        assert_eq!(
            Instant::now() - start,
            drive::BRANCHES_LIMIT - drive::BRANCHES_STOP_RESERVE
        );
        let failure = result.unwrap_err();
        assert!(matches!(failure.code, CallCode::Unavailable));
        assert!(failure.message.starts_with("[STEAM_BRANCH_LIST_TIMEOUT]"));
        assert_eq!(disposition, TransientDisposition::HandedOff);
        finished.await.unwrap();
        assert_eq!(discarded.load(Ordering::SeqCst), 1);
        assert_eq!(spawned.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn completed_prepare_is_rechecked_and_spawns_only_with_a_live_task() {
        // 1) 准备完成的同一时刻任务已被取消：丢弃产物，不启动，由调用方清理。
        let cancelled = Arc::new(AtomicBool::new(false));
        let dropped = Arc::new(AtomicBool::new(false));
        let discarded = Arc::new(AtomicUsize::new(0));
        let spawned = AtomicUsize::new(0);
        let budget = BranchBudget::for_branches(Instant::now());
        struct Product(Arc<AtomicBool>);
        impl Drop for Product {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }
        let prepared_drop = dropped.clone();
        let discarded_by_thread = discarded.clone();
        let result = prepare_and_spawn(
            {
                let cancelled = cancelled.clone();
                move |_| {
                    let product = Product(prepared_drop);
                    cancelled.store(true, Ordering::SeqCst);
                    Ok(product)
                }
            },
            move || {
                discarded_by_thread.fetch_add(1, Ordering::SeqCst);
            },
            |_| {
                spawned.fetch_add(1, Ordering::SeqCst);
                Ok(())
            },
            move || cancelled.load(Ordering::SeqCst),
            std::future::pending(),
            || CallError {
                code: CallCode::Cancelled,
                message: String::new(),
            },
            budget,
        )
        .await;
        assert!(matches!(result.0.unwrap_err().code, CallCode::Cancelled));
        assert_eq!(result.1, TransientDisposition::ClearNow);
        assert!(dropped.load(Ordering::SeqCst));
        assert_eq!(spawned.load(Ordering::SeqCst), 0);
        assert_eq!(discarded.load(Ordering::SeqCst), 0);

        // 2) 正常路径：准备产物原样交给启动步骤，且只启动一次。
        let (result, disposition) = prepare_and_spawn(
            |_| Ok::<_, CallError>(41),
            || panic!("调用方仍在时准备线程不得清理目录"),
            |prepared| Ok(prepared + 1),
            || false,
            std::future::pending(),
            || unreachable!("未取消"),
            BranchBudget::for_branches(Instant::now()),
        )
        .await;
        assert_eq!(result.ok(), Some(42));
        assert_eq!(disposition, TransientDisposition::ClearNow);

        // 3) 准备失败：错误原样返回，不启动，由调用方清理。
        let (result, disposition) = prepare_and_spawn(
            |_| {
                Err::<(), _>(drive::error(
                    CallCode::Unavailable,
                    "[STEAM_START_FAILED] fixture",
                ))
            },
            || panic!("准备失败时目录由调用方清理"),
            |(): ()| -> Result<()> { panic!("准备失败后不得启动") },
            || false,
            std::future::pending(),
            || unreachable!("未取消"),
            BranchBudget::for_branches(Instant::now()),
        )
        .await;
        assert_eq!(result.unwrap_err().message, "[STEAM_START_FAILED] fixture");
        assert_eq!(disposition, TransientDisposition::ClearNow);

        // 4) 入口处已取消或已过执行截止点：连准备线程都不启动。
        let (result, disposition) = prepare_and_spawn(
            |_| panic!("已取消的任务不得开始准备"),
            || (),
            |(): ()| -> Result<()> { panic!("已取消的任务不得启动") },
            || true,
            std::future::pending(),
            || CallError {
                code: CallCode::Cancelled,
                message: String::new(),
            },
            BranchBudget::for_branches(Instant::now()),
        )
        .await;
        assert!(matches!(result.unwrap_err().code, CallCode::Cancelled));
        assert_eq!(disposition, TransientDisposition::ClearNow);
        let (result, disposition) = prepare_and_spawn(
            |_: &PrepareHandle| -> Result<()> {
                panic!("已过截止点的任务不得开始准备")
            },
            || (),
            |(): ()| -> Result<()> { panic!("已过截止点的任务不得启动") },
            || false,
            std::future::pending(),
            || unreachable!("未取消"),
            BranchBudget::for_branches(Instant::now() - drive::BRANCHES_LIMIT),
        )
        .await;
        assert!(
            result
                .unwrap_err()
                .message
                .starts_with("[STEAM_BRANCH_LIST_TIMEOUT]")
        );
        assert_eq!(disposition, TransientDisposition::ClearNow);
    }

    #[tokio::test]
    async fn dropping_the_caller_without_a_signal_still_cleans_up_late_preparation() {
        let discarded = Arc::new(AtomicUsize::new(0));
        let (done, finished) = oneshot::channel::<()>();
        let running = tokio::spawn({
            let discarded = discarded.clone();
            async move {
                prepare_and_spawn(
                    spin_until_abandoned,
                    move || {
                        discarded.fetch_add(1, Ordering::SeqCst);
                        let _ = done.send(());
                    },
                    |_: usize| -> Result<()> { panic!("调用方已消失，不得启动") },
                    || false,
                    std::future::pending(),
                    || unreachable!("未取消"),
                    BranchBudget::for_branches(Instant::now()),
                )
                .await
            }
        });
        tokio::task::yield_now().await;
        // 丢弃整个任务 future：没有人调用 `abandon`，调用方守卫的析构必须完成同样的交接。
        running.abort();
        match running.await {
            Err(join) => assert!(join.is_cancelled()),
            _ => panic!("被丢弃的任务不得返回结果"),
        }
        finished.await.unwrap();
        assert_eq!(discarded.load(Ordering::SeqCst), 1);
    }

    /// 可观测的唤醒器：把对调用方的唤醒转交给外层任务，同时留下信号。
    /// 阻塞任务只在线程函数返回、结果写入之后才唤醒等待它的调用方，
    /// 测试据此确定准备线程已完全收尾，不依赖 sleep。
    #[derive(Default)]
    struct Signalled {
        woken: std::sync::Mutex<bool>,
        signal: std::sync::Condvar,
    }

    impl Signalled {
        /// 包一层唤醒器：唤醒先记录信号，再转交给 `inner`。
        fn waker(self: &Arc<Self>, inner: &Waker) -> Waker {
            Waker::from(Arc::new(Tap {
                inner: inner.clone(),
                signalled: Arc::clone(self),
            }))
        }

        /// 阻塞当前线程直到调用方被唤醒；上限只用于把意外挂起变成失败。
        fn wait(&self) {
            let woken = self.woken.lock().unwrap();
            let (woken, timed_out) = self
                .signal
                .wait_timeout_while(woken, Duration::from_secs(30), |woken| !*woken)
                .unwrap();
            assert!(!timed_out.timed_out() && *woken, "准备线程没有收尾");
        }
    }

    struct Tap {
        inner: Waker,
        signalled: Arc<Signalled>,
    }

    impl Wake for Tap {
        fn wake(self: Arc<Self>) {
            self.wake_by_ref();
        }

        fn wake_by_ref(self: &Arc<Self>) {
            *self.signalled.woken.lock().unwrap() = true;
            self.signalled.signal.notify_all();
            self.inner.wake_by_ref();
        }
    }

    /// 占住目录里一个文件的准备产物：只有它先被释放（删除自己的文件），目录才能被整个删除。
    struct StagedCopy {
        file: std::path::PathBuf,
        released: Arc<AtomicBool>,
    }

    impl Drop for StagedCopy {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.file);
            self.released.store(true, Ordering::SeqCst);
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn settled_preparation_is_cleaned_when_the_caller_is_aborted_before_receiving_it() {
        let spawned = Arc::new(AtomicUsize::new(0));
        let discarded = Arc::new(AtomicUsize::new(0));
        let released = Arc::new(AtomicBool::new(false));
        let home = tempfile::tempdir().unwrap();
        let dir = home.path().join("transient");
        std::fs::create_dir(&dir).unwrap();
        let signalled = Arc::new(Signalled::default());
        // 闸门让准备线程等调用方第一次轮询挂起之后才收尾，交错顺序不由线程快慢决定。
        let (release, gate) = std::sync::mpsc::channel::<()>();
        let running = tokio::spawn({
            let spawned = Arc::clone(&spawned);
            let discarded = Arc::clone(&discarded);
            let (released, signalled) = (Arc::clone(&released), Arc::clone(&signalled));
            let prepared_in = dir.clone();
            let cleaned_up = dir.clone();
            let released_before_cleanup = Arc::clone(&released);
            async move {
                let mut caller = Box::pin(prepare_and_spawn(
                    move |_| {
                        gate.recv().unwrap();
                        std::fs::write(prepared_in.join("steamcmd.exe"), b"MZ").unwrap();
                        Ok(StagedCopy {
                            file: prepared_in.join("steamcmd.exe"),
                            released,
                        })
                    },
                    move || {
                        discarded.fetch_add(1, Ordering::SeqCst);
                        assert!(
                            released_before_cleanup.load(Ordering::SeqCst),
                            "清理目录前必须先释放准备产物"
                        );
                        std::fs::remove_dir(&cleaned_up).unwrap();
                    },
                    |_| {
                        spawned.fetch_add(1, Ordering::SeqCst);
                        Ok(())
                    },
                    || false,
                    std::future::pending(),
                    || unreachable!("未取消"),
                    BranchBudget::for_branches(Instant::now()),
                ));
                std::future::poll_fn(move |outer| {
                    let waker = signalled.waker(outer.waker());
                    caller.as_mut().poll(&mut Context::from_waker(&waker))
                })
                .await
            }
        });
        // 调用方只被轮询这一次：阻塞线程停在闸门上，调用方挂起等待它的结果。
        tokio::task::yield_now().await;
        assert!(!running.is_finished());
        release.send(()).unwrap();
        // 准备线程收尾后才唤醒调用方；单线程 runtime 在测试让出之前不会再次轮询调用方。
        signalled.wait();
        assert!(!running.is_finished());
        assert_eq!(spawned.load(Ordering::SeqCst), 0);
        // 等同 SDK 关停：调用方尚未被再次轮询就被 abort 丢弃，准备结果无人接收。
        running.abort();
        match running.await {
            Err(join) => assert!(join.is_cancelled()),
            _ => panic!("被丢弃的任务不得返回结果"),
        }
        assert_eq!(spawned.load(Ordering::SeqCst), 0);
        assert!(released.load(Ordering::SeqCst));
        assert_eq!(discarded.load(Ordering::SeqCst), 1);
        assert!(!dir.exists());
    }

    #[test]
    fn cleanup_ownership_is_handed_over_exactly_once_in_every_interleaving() {
        struct Product(Arc<AtomicBool>);
        impl Drop for Product {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }
        let cleaned = std::cell::Cell::new(0);
        let count = || cleaned.set(cleaned.get() + 1);
        let fresh = || Arc::new(AtomicBool::new(false));

        // 线程先收尾、调用方未接收即被丢弃：调用方守卫先释放产物，再清理一次。
        let released = fresh();
        let discarded = {
            let released = Arc::clone(&released);
            move || {
                assert!(released.load(Ordering::SeqCst), "清理前必须先释放产物");
                count();
            }
        };
        let (guard, settler, handle) = CallerGuard::<Product, _>::handover(discarded);
        settler.finish(Ok(Product(Arc::clone(&released))));
        // 调用方仍在：即使线程已经收尾也不清理，产物留在交接槽等待接收。
        assert!(!handle.is_abandoned());
        assert!(!released.load(Ordering::SeqCst));
        assert_eq!(cleaned.get(), 0);
        drop(guard);
        assert!(released.load(Ordering::SeqCst));
        assert_eq!(cleaned.get(), 1);

        // 调用方先停止等待（取消或截止）、线程后收尾：准备线程清理一次。
        let (mut guard, settler, handle) = CallerGuard::<Product, _>::handover(count);
        assert_eq!(guard.abandon(), TransientDisposition::HandedOff);
        assert!(handle.is_abandoned());
        settler.finish(Ok(Product(fresh())));
        assert_eq!(cleaned.get(), 2);
        drop(handle);
        drop(guard);
        assert_eq!(cleaned.get(), 2);

        // 调用方未经 `abandon` 就被丢弃、线程后收尾：等同撤离，准备线程清理一次。
        let (guard, settler, handle) = CallerGuard::<Product, _>::handover(count);
        drop(guard);
        assert!(handle.is_abandoned());
        settler.finish(Err(drive::error(CallCode::Unavailable, "fixture")));
        assert_eq!(cleaned.get(), 3);
        drop(handle);

        // 调用方仍在并显式接收：不清理；克隆句柄的析构不冒充撤离，守卫随后析构也不改变结果。
        let (mut guard, settler, handle) = CallerGuard::<Product, _>::handover(count);
        drop(handle.clone());
        assert!(!handle.is_abandoned());
        settler.finish(Ok(Product(fresh())));
        assert!(!handle.is_abandoned());
        drop(handle);
        assert!(guard.receive().is_some_and(|prepared| prepared.is_ok()));
        drop(guard);
        assert_eq!(cleaned.get(), 3);

        // 线程收尾后调用方取消或截止：产物立即释放，目录交回调用方清理，回调不重复执行。
        let (mut guard, settler, handle) = CallerGuard::<Product, _>::handover(count);
        let released = fresh();
        settler.finish(Ok(Product(Arc::clone(&released))));
        assert_eq!(guard.abandon(), TransientDisposition::ClearNow);
        assert!(released.load(Ordering::SeqCst));
        drop(handle);
        drop(guard);
        assert_eq!(cleaned.get(), 3);

        // 调用方已撤离时准备过程 panic：Drop 完成交接并清理一次。
        let (guard, settler, handle) = CallerGuard::<Product, _>::handover(count);
        drop(guard);
        drop(handle);
        let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
            let _settler = settler;
            panic!("准备过程崩溃");
        }));
        assert!(panicked.is_err());
        assert_eq!(cleaned.get(), 4);

        // 调用方仍在时准备过程 panic，或闭包尚未运行就被取消：不清理，
        // 由收到异常的调用方按 `ClearNow` 处理；此后调用方撤离也不重复。
        let (mut guard, settler, handle) = CallerGuard::<Product, _>::handover(count);
        drop(settler);
        assert!(!handle.is_abandoned());
        assert!(guard.receive().is_none());
        drop(handle);
        drop(guard);
        assert_eq!(cleaned.get(), 4);

        // 闭包尚未运行就被取消，而调用方已撤离：随闭包移动的交接责任清理一次。
        let (guard, settler, handle) = CallerGuard::<Product, _>::handover(count);
        drop(guard);
        drop(settler);
        drop(handle);
        assert_eq!(cleaned.get(), 5);
    }
}
