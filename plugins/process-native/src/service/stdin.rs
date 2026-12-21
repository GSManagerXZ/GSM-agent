use super::*;
use crate::model::SendCommandInput;
use crate::platform::StdinWrite;
use std::{
    io,
    sync::atomic::{AtomicBool, Ordering},
};

const WRITE_LIMIT: Duration = Duration::from_secs(2);

impl Service {
    pub fn send_command(
        &self,
        key: String,
        input: SendCommandInput,
        cancel: &AtomicBool,
    ) -> Answer {
        let key = task_key(Some(key))?;
        let bytes = input.line()?;
        let id = input.instance_id;
        let run_id = input.run_id;
        let fingerprint = fingerprint(&("instance.sendCommand", &input))?;
        let process = {
            let mut inner = self.inner.lock().unwrap();
            if let Some(operation) = inner.data.operations.get(&key) {
                return if operation.fingerprint == fingerprint {
                    result(operation)
                } else {
                    Err(Fault::invalid("原任务键不属于此输入操作"))
                };
            }
            writable(&inner)?;
            if inner.busy.contains(&id) {
                return Err(Fault::unavailable("实例已有在途操作，本次命令未写入"));
            }
            let run = find(&inner.data, id)?
                .run
                .as_ref()
                .filter(|run| run.run_id == run_id && run.state == State::Running)
                .ok_or_else(|| Fault::missing("原运行代次不在运行，未写入标准输入"))?;
            if run.mode != model::Mode::Native {
                return Err(Fault::unavailable("PTY 使用原终端输入，未写入普通 stdin"));
            }
            if !run.managed_stdin {
                return Err(Fault::unavailable(
                    "此代次没有可用的受管 stdin；请启用配置并重启实例，未写入命令",
                ));
            }
            let process = inner
                .active
                .get(&id)
                .cloned()
                .ok_or_else(|| Fault::unavailable("缺少原运行句柄，未写入标准输入"))?;
            self.commit(&mut inner, |data| {
                data.operations.insert(
                    key.clone(),
                    Operation {
                        fingerprint,
                        owner_id: self.owner,
                        instance_id: id,
                        result: None,
                    },
                );
            })?;
            inner.busy.insert(id);
            process
        };
        let (written, reason) =
            write_line(
                &bytes,
                cancel,
                WRITE_LIMIT,
                |remaining, deadline| match process.try_lock() {
                    Ok(mut process) => process.write_stdin(remaining, deadline),
                    Err(std::sync::TryLockError::WouldBlock) => {
                        Err(io::ErrorKind::WouldBlock.into())
                    }
                    Err(std::sync::TryLockError::Poisoned(_)) => {
                        Err(io::Error::other("原运行句柄锁不可用"))
                    }
                },
            );
        let partial = written != 0 && written < bytes.len();
        let lost_pipe = matches!(&reason, Some(WriteEnd::Io(error)) if error.kind() == io::ErrorKind::BrokenPipe);
        let delivery = if written == bytes.len() {
            "written"
        } else if partial {
            "partial"
        } else {
            "not_written"
        };
        let mut receipt =
            json!({"instanceId":id,"runId":run_id,"delivery":delivery,"bytesWritten":written});
        if written == 0 && matches!(reason, Some(WriteEnd::Cancelled)) {
            receipt["cancelled"] = json!(true);
        }
        let answer = match reason {
            #[cfg(windows)]
            Some(WriteEnd::Unknown(reason)) => Err(Fault::unknown(format!(
                "无法确认控制台输入结果：{reason}；已停用本代输入，请核对原运行，不要重发"
            ))),
            other => {
                if let Some(reason) = other {
                    receipt["reason"] = json!(reason.message());
                }
                Ok(receipt)
            }
        };
        let mut inner = self.inner.lock().unwrap();
        let poisoned = find(&inner.data, id)?
            .run
            .clone()
            .filter(|run| {
                (partial || lost_pipe || answer.is_err())
                    && run.run_id == run_id
                    && run.managed_stdin
            })
            .map(|mut run| {
                // 不关闭管道以免触发 EOF；后续命令不得接到未完成的一行上。
                run.managed_stdin = false;
                run
            });
        let committed = self.commit(&mut inner, |data| {
            data.operations.get_mut(&key).expect("已有输入意图").result = Some(answer.clone());
            if let Some(run) = &poisoned {
                data.update_run(id, run.clone());
            }
        });
        if committed.is_err()
            && let Some(run) = poisoned
        {
            inner.data.update_run(id, run);
        }
        inner.busy.remove(&id);
        self.changed.notify_all();
        committed.map_err(|error| {
            Fault::unknown(format!(
                "原命令回执未能持久化，不要重新发送：{}",
                error.message
            ))
        })?;
        answer
    }
}

enum WriteEnd {
    Cancelled,
    TimedOut,
    Io(io::Error),
    #[cfg(windows)]
    Unknown(String),
}
impl WriteEnd {
    fn message(self) -> String {
        match self {
            Self::Cancelled => "等待输入管道时已取消".into(),
            Self::TimedOut => "在时限内无法完成标准输入写入".into(),
            Self::Io(error) => format!("标准输入写入失败：{error}"),
            #[cfg(windows)]
            Self::Unknown(reason) => reason,
        }
    }
}

fn write_line(
    bytes: &[u8],
    cancel: &AtomicBool,
    limit: Duration,
    mut write: impl FnMut(&[u8], Instant) -> io::Result<StdinWrite>,
) -> (usize, Option<WriteEnd>) {
    let deadline = Instant::now() + limit;
    let mut written = 0;
    while written < bytes.len() {
        if cancel.load(Ordering::Acquire) {
            return (written, Some(WriteEnd::Cancelled));
        }
        if Instant::now() >= deadline {
            return (written, Some(WriteEnd::TimedOut));
        }
        match write(&bytes[written..], deadline) {
            #[cfg(windows)]
            Ok(StdinWrite::Unknown(reason)) => return (written, Some(WriteEnd::Unknown(reason))),
            #[cfg(windows)]
            Ok(StdinWrite::Partial(n)) => {
                return (
                    written + n,
                    Some(WriteEnd::Io(io::Error::other(
                        "控制台只接受了部分按键，已停用本代输入，请核对原运行，不要重发",
                    ))),
                );
            }
            Ok(StdinWrite::Bytes(n)) if n != 0 => {
                written += n;
                continue;
            }
            Ok(StdinWrite::Bytes(_)) => (),
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                ) => {}
            Err(error) => return (written, Some(WriteEnd::Io(error))),
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    (written, None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn newline_is_only_added_by_runner_and_utf8_limit_counts_bytes() {
        let input = |text: String| SendCommandInput {
            instance_id: Uuid::new_v4(),
            run_id: Uuid::new_v4(),
            text,
        };
        assert_eq!(
            input(" 你好 ".into()).line().unwrap(),
            " 你好 \n".as_bytes()
        );
        assert_eq!(input("界".repeat(1365)).line().unwrap().len(), 4096);
        for invalid in [
            "界".repeat(1366),
            "".into(),
            "a\nb".into(),
            "a\rb".into(),
            "a\0b".into(),
        ] {
            assert!(input(invalid).line().is_err());
        }
    }

    #[test]
    fn backpressure_is_bounded_and_cancellation_keeps_known_partial_bytes() {
        let cancel = AtomicBool::new(false);
        let (n, end) = write_line(b"text\n", &cancel, Duration::from_millis(15), |_, _| {
            Ok(StdinWrite::Bytes(0))
        });
        assert_eq!(n, 0);
        assert!(matches!(end, Some(WriteEnd::TimedOut)));
        let (n, end) = write_line(b"text\n", &cancel, WRITE_LIMIT, |line, _| {
            assert_eq!(line, b"text\n");
            cancel.store(true, Ordering::Release);
            Ok(StdinWrite::Bytes(2))
        });
        assert_eq!(n, 2);
        assert!(matches!(end, Some(WriteEnd::Cancelled)));
        let (n, end) = write_line(b"text\n", &cancel, WRITE_LIMIT, |_, _| {
            panic!("已取消，不写入")
        });
        assert_eq!(n, 0);
        assert!(matches!(end, Some(WriteEnd::Cancelled)));
    }

    #[cfg(windows)]
    #[test]
    fn incomplete_console_delivery_never_resumes_or_replays() {
        for uncertain in [false, true] {
            let mut calls = 0;
            let (written, end) =
                write_line(b"text\n", &AtomicBool::new(false), WRITE_LIMIT, |_, _| {
                    calls += 1;
                    assert_eq!(calls, 1);
                    Ok(if uncertain {
                        StdinWrite::Unknown("未收到回执".into())
                    } else {
                        StdinWrite::Partial(3)
                    })
                });
            if uncertain {
                assert!(matches!(end, Some(WriteEnd::Unknown(_))));
            } else {
                assert_eq!(written, 3);
                assert!(matches!(end, Some(WriteEnd::Io(_))));
            }
        }
    }

    #[test]
    fn interrupted_dispatch_is_unknown_after_runner_reopens_and_never_replayed() {
        let root = tempfile::tempdir().unwrap();
        let input = SendCommandInput {
            instance_id: Uuid::new_v4(),
            run_id: Uuid::new_v4(),
            text: "一次命令".into(),
        };
        let first = Service::open(root.path(), Uuid::new_v4(), false).unwrap();
        first
            .commit(&mut first.inner.lock().unwrap(), |data| {
                data.operations.insert(
                    "original".into(),
                    Operation {
                        fingerprint: fingerprint(&("instance.sendCommand", &input)).unwrap(),
                        owner_id: first.owner,
                        instance_id: input.instance_id,
                        result: None,
                    },
                );
            })
            .unwrap();
        drop(first);
        let next = Service::open(root.path(), Uuid::new_v4(), false).unwrap();
        let check = read_action(
            &next.inner.lock().unwrap().data,
            "instance.operation",
            json!({"taskId":"original"}),
        );
        assert!(matches!(
            check.unwrap_err().code,
            gsm_plugin_sdk::CallCode::OutcomeUnknown
        ));
        let repeated = next.send_command("original".into(), input, &AtomicBool::new(false));
        assert!(matches!(
            repeated.unwrap_err().code,
            gsm_plugin_sdk::CallCode::OutcomeUnknown
        ));
        assert!(
            store::read_data(root.path()).unwrap().operations["original"]
                .result
                .is_none()
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn pending_input_excludes_direct_kill_and_the_old_run_cannot_affect_the_new() {
        let root = tempfile::tempdir().unwrap();
        let runner = Arc::new(Service::open(root.path(), Uuid::new_v4(), false).unwrap());
        let save = |instance_id, enabled| {
            runner.save(parse(json!({
            "instanceId":instance_id, "name":"stdin", "config":{"mode":"native","program":"/bin/sleep","args":["30"],"managedStdin":enabled}
        })).unwrap(), true).unwrap()
        };
        let original = save(None, false);
        let id: Uuid = original["instanceId"].as_str().unwrap().parse().unwrap();
        let lifecycle = |task: &str, kind, run_id| {
            runner.lifecycle(
                task.into(),
                kind,
                LifecycleInput {
                    instance_id: id,
                    run_id,
                    stop_input: None,
                },
            )
        };
        let start = |task| {
            lifecycle(task, Lifecycle::Start, None).unwrap()["run"]["runId"]
                .as_str()
                .unwrap()
                .parse::<Uuid>()
                .unwrap()
        };
        let old_run = start("start-old");
        let input = |run_id| SendCommandInput {
            instance_id: id,
            run_id,
            text: "一次命令".into(),
        };
        let cancel = AtomicBool::new(false);
        assert!(save(Some(id), true)["run"].get("managedStdin").is_none());
        assert!(
            runner
                .send_command("not-enabled".into(), input(old_run), &cancel)
                .is_err()
        );
        assert_eq!(
            lifecycle("kill-old", Lifecycle::Kill, Some(old_run)).unwrap()["stopMode"],
            "forced"
        );
        let new_run = start("start-new");
        assert_ne!(new_run, old_run);
        assert!(lifecycle("stale-kill", Lifecycle::Kill, Some(old_run)).is_err());
        let process = runner.inner.lock().unwrap().active[&id].clone();
        let mut blocked = false;
        for _ in 0..512 {
            if let Err(error) = process
                .lock()
                .unwrap()
                .write_stdin(&[b'x'; 4096], Instant::now() + WRITE_LIMIT)
            {
                assert_eq!(error.kind(), io::ErrorKind::WouldBlock);
                blocked = true;
                break;
            }
        }
        assert!(blocked);
        let receipt = std::thread::scope(|scope| {
            let pending =
                scope.spawn(|| runner.send_command("input".into(), input(new_run), &cancel));
            let deadline = Instant::now() + Duration::from_secs(1);
            loop {
                if runner
                    .inner
                    .lock()
                    .unwrap()
                    .data
                    .operations
                    .contains_key("input")
                {
                    break;
                }
                assert!(Instant::now() < deadline, "原输入意图没有持久化");
                std::thread::sleep(Duration::from_millis(5));
            }
            assert!(
                lifecycle("competing-kill", Lifecycle::Kill, Some(new_run))
                    .unwrap_err()
                    .message
                    .contains("在途")
            );
            cancel.store(true, Ordering::Release);
            pending.join().unwrap().unwrap()
        });
        assert_eq!(receipt["delivery"], "not_written");
        assert_eq!(receipt["cancelled"], true);
        assert_eq!(receipt["bytesWritten"], 0);
        let killed = lifecycle("kill-new", Lifecycle::Kill, Some(new_run)).unwrap();
        assert_eq!(killed["run"]["runId"], json!(new_run));
        assert_eq!(killed["run"]["state"], "stopped");
        assert_eq!(
            lifecycle("kill-new", Lifecycle::Kill, Some(new_run)).unwrap(),
            killed
        );
    }
}
