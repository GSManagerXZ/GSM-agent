use super::*;
use std::time::Duration;
use tokio::time::{Instant, sleep, timeout_at};

const WAIT: Duration = Duration::from_secs(30);
const POLL: Duration = Duration::from_millis(500);
const FORCED_WAIT: Duration = Duration::from_secs(5);

impl Service {
    pub(super) async fn stop_by_command(
        &self,
        guard: &Guard,
        data: &mut Data,
        engine: &Engine,
        task: &str,
        target: &Target,
        original: &ContainerInspect,
        started_at: &str,
    ) -> Result<Value, Fault> {
        if !original.state.running || original.state.paused {
            return Err(Fault::unavailable(
                "Docker 主终端当前不可写（容器未运行或已暂停），未发送停止命令",
            ));
        }
        let id = target.instance_id;
        let run = target.run_id.expect("已校验停止命令的运行代次");
        let mut control = self.stop_control.open(id, run)?;
        let mut command = CommandStop {
            container_id: original.id.clone(),
            run_id: run,
            deadline_ms: wall_deadline(WAIT),
            forced: false,
        };
        let deadline = Instant::now() + WAIT;
        phase(guard, data, task, Some(command_phase(started_at, &command)))?;
        let input = timeout_at(deadline, async {
            let mut attached =
                tokio::io::split(engine.attach(&command.container_id, true).await.map_err(
                    |e| Fault::unavailable(format!("未打开原 Docker 主终端，未发送停止命令：{e}")),
                )?);
            // attach 本身不执行命令；写入前再核对 Engine、完整 ID、TTY 配置和原启动戳。
            let hit = self
                .check_control_target(engine, data, id, &command.container_id, started_at)
                .await
                .map_err(|e| {
                    Fault::unavailable(format!(
                        "未核实原 Docker 主终端，未发送停止命令：{}",
                        e.message
                    ))
                })?;
            if !hit.state.running || hit.state.paused {
                return Err(Fault::unavailable(
                    "Docker 主终端当前不可写（容器未运行或已暂停），未发送停止命令",
                ));
            }
            if !crate::terminal::write_input(
                &mut attached,
                &mut [0; 8192],
                target.stop_input.as_bytes(),
            )
            .await
            {
                return Err(Fault::unknown("未确认停止命令完整写入原 Docker 主终端"));
            }
            Ok(attached)
        })
        .await
        .unwrap_or_else(|_| Err(Fault::unknown("向原 Docker 主终端派发停止命令超时")));

        // write_all 只确认本机 socket 接收。立刻挂断可能抢在 Engine 转交 TTY 之前。
        // 原任务持有两半并排空输出；断流不是退出证据，仍只按原代次查证，不重发。
        let (mut attached, input_error) = match input {
            Ok(socket) => (Some(socket), None),
            Err(error) => (None, Some(error)),
        };
        let completion = async {
            let (result, request) = {
                let exit = self.wait_command_exit(engine, data, id, &command, started_at, deadline);
                tokio::pin!(exit);
                tokio::select! {
                    biased;
                    result = &mut exit => (Some(result), None),
                    request = &mut control.receiver => (None, request.ok()),
                }
            };
            if let Some(result) = result {
                control.close();
                return finish_command(guard, data, task, id, false, result, input_error);
            }
            let mut deadline = deadline;
            if let Some(request) = request {
                match self
                    .check_control_target(engine, data, id, &command.container_id, started_at)
                    .await
                {
                    Err(error) => {
                        let _ = request.send(Err(error));
                    }
                    Ok(_) => {
                        // 只有 Engine kill 的不明回执可能伤及同容器新代次；重用原保护阶段。
                        if let Err(error) = phase(
                            guard,
                            data,
                            task,
                            Some(Phase::StopUnconfirmed {
                                container_id: command.container_id.clone(),
                            }),
                        ) {
                            let _ = request.send(Err(error.clone()));
                            return Err(error);
                        }
                        command.forced = send_force(engine, &command.container_id, request).await?;
                        if command.forced {
                            deadline = deadline.max(Instant::now() + FORCED_WAIT);
                            command.deadline_ms =
                                command.deadline_ms.max(wall_deadline(FORCED_WAIT));
                        }
                        phase(guard, data, task, Some(command_phase(started_at, &command)))?;
                    }
                }
            }
            let result = self
                .wait_command_exit(engine, data, id, &command, started_at, deadline)
                .await;
            finish_command(guard, data, task, id, command.forced, result, input_error)
        };
        tokio::pin!(completion);
        if let Some((read, _)) = &mut attached {
            let mut sink = tokio::io::sink();
            tokio::select! {
                biased;
                result = &mut completion => return result,
                _ = tokio::io::copy(read, &mut sink) => (),
            }
        }
        completion.await
    }

    async fn wait_command_exit(
        &self,
        engine: &Engine,
        data: &Data,
        id: Uuid,
        command: &CommandStop,
        started_at: &str,
        deadline: Instant,
    ) -> Result<ContainerInspect, Fault> {
        let mut last_error = None;
        let result = timeout_at(deadline, async {
            loop {
                let hit = async {
                    engine.check_identity().await.map_err(unavailable)?;
                    self.observe(engine, data, id).await
                }
                .await;
                match hit {
                    Ok(Some(hit)) if same_command_run(&hit, started_at, command)? => {
                        if exited(&hit) {
                            return Ok(hit);
                        }
                        last_error = None;
                    }
                    Ok(_) => return Err(original_unverified()),
                    Err(error) => last_error = Some(error.message),
                }
                sleep(POLL).await;
            }
        })
        .await;
        result.unwrap_or_else(|_| Err(stop_timeout(last_error.as_deref())))
    }
}

fn command_phase(started_at: &str, command: &CommandStop) -> Phase {
    Phase::Stopping {
        started_at: started_at.to_owned(),
        command: Some(command.clone()),
        kill_run_id: None,
    }
}

fn wall_deadline(wait: Duration) -> i64 {
    chrono::Utc::now().timestamp_millis() + wait.as_millis() as i64
}

fn same_command_run(
    hit: &ContainerInspect,
    started_at: &str,
    command: &CommandStop,
) -> Result<bool, Fault> {
    Ok(hit.id == command.container_id
        && start_time(&hit.state.started_at)?.as_deref() == Some(started_at))
}

fn exited(hit: &ContainerInspect) -> bool {
    stopped(hit) && hit.state.status == "exited"
}

fn original_unverified() -> Fault {
    Fault::unknown("无法在原容器核实原运行代次退出；未重发停止命令，也未继续操作")
}

fn stop_timeout(detail: Option<&str>) -> Fault {
    let message =
        "等待原 Docker 运行代次退出超时；未重发停止命令或自动强停，请核对原任务及实例状态";
    Fault::unavailable(detail.map_or_else(|| message.into(), |e| format!("{message}：{e}")))
}

fn finish_command(
    guard: &Guard,
    data: &mut Data,
    task: &str,
    id: Uuid,
    forced: bool,
    result: Result<ContainerInspect, Fault>,
    input_error: Option<Fault>,
) -> Result<Value, Fault> {
    let result = result
        .and_then(|hit| {
            let entry = get_mut(data, id)?;
            observe_run(entry, Some(&hit))?;
            stopped_reply(entry, forced)
        })
        .map_err(|mut fault| {
            if let Some(input) = input_error {
                fault.message = format!("{}；{}", fault.message, input.message);
            }
            fault
        });
    let op = data.operations.get_mut(task).expect("已保存停止命令的意图");
    op.phase = None;
    op.result = Some(result.clone());
    guard.write(data).map_err(as_unknown)?;
    result
}

pub(super) fn reconcile_command(
    entry: &Entry,
    hit: Option<&ContainerInspect>,
    started_at: &str,
    command: &CommandStop,
) -> Result<Option<Result<Value, Fault>>, Fault> {
    let Some(hit) = hit else {
        return Ok(Some(Err(original_unverified())));
    };
    if !same_command_run(hit, started_at, command)?
        || entry
            .instance
            .run
            .as_ref()
            .is_none_or(|run| run.run_id != command.run_id)
    {
        return Ok(Some(Err(original_unverified())));
    }
    if exited(hit) {
        return Ok(Some(stopped_reply(entry, command.forced)));
    }
    if wall_deadline(Duration::ZERO) >= command.deadline_ms {
        return Ok(Some(Err(stop_timeout(Some(
            "Worker 中断后只核对原代次，停止命令写入未确认",
        )))));
    }
    Ok(None)
}
