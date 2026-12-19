//! 发布私有暂存对象时的瞬态共享冲突有限退避重试（平台中立纯逻辑，便于跨平台单测）。
//!
//! Windows 防毒软件可能在写入与发布窗口以不含 `FILE_SHARE_DELETE` 的方式
//! 抢先打开本进程刚创建的私有暂存对象，使基于句柄的改名收到瞬态
//! `ERROR_SHARING_VIOLATION`（os error 32）。这里仅对该错误做有限次短退避
//! 重试；任何其他错误（`AlreadyExists`、`AccessDenied`、`NotFound` 等）
//! 零重试立即返回。
use std::{io, thread, time::Duration};

/// 私有暂存对象发布重试的最大次数；退避 10/20/40/80/160ms，总计约 310ms。
pub const STAGE_RENAME_RETRIES: u32 = 5;

/// 第 `attempt`（从 0 起）次重试前的退避时长。
pub fn stage_rename_backoff(attempt: u32) -> Duration {
    Duration::from_millis(10 << attempt)
}

/// 是否为发布窗口内可能自行消失的瞬态 `ERROR_SHARING_VIOLATION`。
pub fn is_transient_sharing_violation(error: &io::Error) -> bool {
    error.raw_os_error() == Some(32)
}

/// 仅对瞬态共享冲突做有限退避重试；`sleep` 抽象便于跨平台单测注入。
pub fn retry_transient_sharing_with<T>(
    mut sleep: impl FnMut(Duration),
    mut op: impl FnMut() -> io::Result<T>,
) -> io::Result<T> {
    let mut attempt = 0;
    loop {
        match op() {
            Ok(value) => return Ok(value),
            Err(error)
                if attempt < STAGE_RENAME_RETRIES && is_transient_sharing_violation(&error) =>
            {
                sleep(stage_rename_backoff(attempt));
                attempt += 1;
            }
            Err(error) => return Err(error),
        }
    }
}

/// 以真实退避执行 [`retry_transient_sharing_with`]。
pub fn retry_transient_sharing<T>(op: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    retry_transient_sharing_with(thread::sleep, op)
}

/// 按发布来源分流瞬态共享冲突处理（平台中立纯逻辑，便于跨平台单测）：
/// - `retry_stage == true`：发布本进程刚创建的私有暂存对象（`Stage::publish`），
///   允许有限退避重试；
/// - `retry_stage == false`：发布用户既有源文件（`Instance::rename` 携带
///   `replacement` 复用 `replace_handle`），底层改名仅执行一次，任何错误
///   （含瞬态 os error 32）零重试、零退避立即返回原错误，绝不掩盖外部
///   进程造成的共享冲突。
pub fn retry_by_source_with<T>(
    sleep: impl FnMut(Duration),
    retry_stage: bool,
    mut op: impl FnMut() -> io::Result<T>,
) -> io::Result<T> {
    if retry_stage {
        retry_transient_sharing_with(sleep, op)
    } else {
        op()
    }
}

/// 以真实退避执行 [`retry_by_source_with`]。
pub fn retry_by_source<T>(retry_stage: bool, op: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    retry_by_source_with(thread::sleep, retry_stage, op)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    /// 统计调用次数；`failures` 为瞬态共享冲突的连续失败次数。
    fn flaky(failures: usize) -> (impl FnMut() -> io::Result<&'static str>, Arc<Mutex<usize>>) {
        let calls = Arc::new(Mutex::new(0usize));
        let counter = calls.clone();
        (
            move || {
                let mut calls = calls.lock().unwrap();
                *calls += 1;
                if *calls <= failures {
                    Err(io::Error::from_raw_os_error(32))
                } else {
                    Ok("published")
                }
            },
            counter,
        )
    }

    #[test]
    fn transient_sharing_violation_succeeds_within_retries() {
        let (op, calls) = flaky(3);
        let mut sleeps = Vec::new();
        let result = retry_transient_sharing_with(|d| sleeps.push(d), op).unwrap();
        assert_eq!(result, "published");
        assert_eq!(*calls.lock().unwrap(), 4);
        assert_eq!(sleeps, [10, 20, 40].map(Duration::from_millis).to_vec());
    }

    #[test]
    fn persistent_sharing_violation_returns_original_error_at_limit() {
        let (op, calls) = flaky(usize::MAX);
        let mut sleeps = Vec::new();
        let error = retry_transient_sharing_with(|d| sleeps.push(d), op).unwrap_err();
        assert_eq!(error.raw_os_error(), Some(32));
        assert_eq!(*calls.lock().unwrap(), STAGE_RENAME_RETRIES as usize + 1);
        assert_eq!(sleeps.len(), STAGE_RENAME_RETRIES as usize);
        assert_eq!(
            sleeps.as_slice(),
            [10, 20, 40, 80, 160].map(Duration::from_millis).as_slice()
        );
    }

    #[test]
    fn other_errors_return_immediately_without_retry() {
        let calls = Arc::new(Mutex::new(0usize));
        let counter = calls.clone();
        let op = move || {
            *counter.lock().unwrap() += 1;
            Err::<&'static str, _>(io::Error::from(io::ErrorKind::PermissionDenied))
        };
        let error = retry_transient_sharing_with(|_| panic!("非瞬态错误不得退避"), op).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(*calls.lock().unwrap(), 1);
    }

    #[test]
    fn backoff_schedule_and_status_check() {
        assert!(is_transient_sharing_violation(
            &io::Error::from_raw_os_error(32)
        ));
        assert!(!is_transient_sharing_violation(
            &io::Error::from_raw_os_error(5)
        ));
        assert!(!is_transient_sharing_violation(&io::Error::new(
            io::ErrorKind::AlreadyExists,
            "already exists"
        )));
        assert_eq!(
            (0..STAGE_RENAME_RETRIES)
                .map(stage_rename_backoff)
                .collect::<Vec<_>>()
                .as_slice(),
            [10, 20, 40, 80, 160].map(Duration::from_millis).as_slice()
        );
    }

    /// 回归：`Stage::publish` 实例上传分支的租期校验位于重试闭包内部。
    /// 首次底层改名返回瞬态 `os error 32`，退避等待期间时钟跨过 `before`
    /// 截止时刻，第二次进入闭包时必须先发现许可过期并直接返回过期错误，
    /// 底层改名操作不得再执行第二次。
    #[test]
    fn publish_deadline_expires_during_backoff_blocks_second_rename() {
        use std::time::UNIX_EPOCH;
        let before = Some(1_500_u64);
        let now_ms = Arc::new(Mutex::new(1_495_u128));
        let renames = Arc::new(Mutex::new(0_usize));
        let op = {
            let clock = now_ms.clone();
            let renames = renames.clone();
            move || {
                // 与 windows/relative.rs `Stage::publish` else 分支的闭包同构：
                // 每一次底层改名尝试前都重新校验发布许可。
                if let Some(unix_ms) = before {
                    let now = UNIX_EPOCH + Duration::from_millis(*clock.lock().unwrap() as u64);
                    crate::check_publish_time_at(unix_ms, now)?;
                }
                let mut renames = renames.lock().unwrap();
                *renames += 1;
                if *renames == 1 {
                    Err(io::Error::from_raw_os_error(32))
                } else {
                    Ok("published")
                }
            }
        };
        let mut sleeps = Vec::new();
        let error = retry_transient_sharing_with(
            |d| {
                *now_ms.lock().unwrap() += d.as_millis();
                sleeps.push(d);
            },
            op,
        )
        .unwrap_err();
        // 许可过期错误（PermissionDenied，非 os error 32）零重试立即中止循环。
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        assert!(!is_transient_sharing_violation(&error));
        assert_eq!(*renames.lock().unwrap(), 1);
        assert_eq!(sleeps, [10].map(Duration::from_millis).to_vec());
    }

    /// 回归（GPT 只读复审 BLOCKER）：`Instance::rename` 携带 `replacement`
    /// 复用 `replace_handle` 时传入的是用户既有源文件而非私有暂存文件。
    /// 既有源文件遇到瞬态 `os error 32` 必须零重试零退避：底层改名仅调用
    /// 一次并立即返回原错误；成功发布同样只调用一次。
    #[test]
    fn existing_source_rename_never_retries_transient_sharing() {
        let calls = Arc::new(Mutex::new(0usize));
        let counter = calls.clone();
        let op = move || {
            *counter.lock().unwrap() += 1;
            Err::<&'static str, _>(io::Error::from_raw_os_error(32))
        };
        let error = retry_by_source_with(|_| panic!("既有源文件发布不得退避 sleep"), false, op)
            .unwrap_err();
        assert_eq!(error.raw_os_error(), Some(32));
        assert_eq!(*calls.lock().unwrap(), 1);

        let calls = Arc::new(Mutex::new(0usize));
        let counter = calls.clone();
        let op = move || {
            *counter.lock().unwrap() += 1;
            Ok::<&'static str, io::Error>("published")
        };
        let result =
            retry_by_source_with(|_| panic!("既有源文件发布不得退避 sleep"), false, op).unwrap();
        assert_eq!(result, "published");
        assert_eq!(*calls.lock().unwrap(), 1);
    }

    /// `retry_by_source(true)` 分流到私有暂存重试路径：瞬态共享冲突按既有
    /// 退避表逐次重试直至成功。
    #[test]
    fn private_stage_source_retries_transient_sharing() {
        let (op, calls) = flaky(2);
        let mut sleeps = Vec::new();
        let result = retry_by_source_with(|d| sleeps.push(d), true, op).unwrap();
        assert_eq!(result, "published");
        assert_eq!(*calls.lock().unwrap(), 3);
        assert_eq!(sleeps, [10, 20].map(Duration::from_millis).to_vec());
    }
}
