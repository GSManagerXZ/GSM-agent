use super::{
    Client, Event, Journal, POLL, Run, Service, StreamError, TerminalTarget, decode, disk, invalid,
    proto, unavailable,
};
use crate::engine::AttachStream;
use std::{future::pending, time::Duration};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt, ReadHalf, WriteHalf},
    sync::mpsc,
    time::{sleep, timeout},
};

const MAX_INPUT: usize = 32 * 1024;
const MAX_SIZE: u32 = 4096;
const WRITE_TIMEOUT: Duration = Duration::from_secs(2);
pub(crate) type InputSocket = (ReadHalf<AttachStream>, WriteHalf<AttachStream>);

pub(super) async fn serve(
    service: &Service,
    run: Run,
    expected: &TerminalTarget,
    journal: &Journal,
    mut incoming: mpsc::Receiver<Vec<u8>>,
    acks: mpsc::Sender<Event>,
) -> Result<(), StreamError> {
    let mut socket = None;
    let mut last_id = 0;
    let mut scratch = vec![0; 8192];
    loop {
        let frame = tokio::select! {
            frame = incoming.recv() => frame,
            () = drain(&mut socket, &mut scratch) => {
                socket = None;
                continue;
            }
        };
        let Some(frame) = frame else {
            // 仅关闭本地输入连接；不会向容器发送 stdin EOF，仍可交付尾部输出。
            drop(socket);
            return pending().await;
        };
        let frame = decode(&frame)?;
        let id = match &frame {
            Client::Open(_) => return Err(invalid("Docker 终端不能重复 Open 或切换运行")),
            Client::Input(request) => request.id,
            Client::Resize(request) => request.id,
        };
        last_id = next_id(last_id, id)?;
        // 先预留有界回执槽。等待慢客户端时仍持续排空仅用于输入的连接。
        let reserve = acks.reserve();
        tokio::pin!(reserve);
        let permit = loop {
            tokio::select! {
                permit = &mut reserve => break permit.map_err(|_| unavailable("Docker 终端输出已关闭"))?,
                () = drain(&mut socket, &mut scratch) => socket = None,
            }
        };
        let event = match frame {
            Client::Input(request) => {
                let ready = timeout(Duration::from_secs(5), wait_for_capture(journal));
                tokio::pin!(ready);
                loop {
                    tokio::select! {
                        result = &mut ready => {
                            result.map_err(|_| unavailable("Docker 终端采集尚未就绪；未发送输入"))??;
                            break;
                        }
                        () = drain(&mut socket, &mut scratch) => socket = None,
                    }
                }
                input(service, run, expected, &mut socket, &mut scratch, request).await?
            }
            Client::Resize(request) => {
                let resize = resize(service, run, expected, request);
                tokio::pin!(resize);
                loop {
                    tokio::select! {
                        event = &mut resize => break event,
                        () = drain(&mut socket, &mut scratch) => socket = None,
                    }
                }
            }
            Client::Open(_) => unreachable!(),
        };
        permit.send(event);
    }
}

async fn wait_for_capture(journal: &Journal) -> Result<(), StreamError> {
    loop {
        let journal = journal.clone();
        if disk(move || journal.live()).await? {
            return Ok(());
        }
        sleep(POLL).await;
    }
}

fn next_id(last: u64, id: u64) -> Result<u64, StreamError> {
    if id <= last {
        Err(invalid(
            "Docker 终端控制 ID 必须非零且在同一流内递增；未重复派发",
        ))
    } else {
        Ok(id)
    }
}

async fn drain(socket: &mut Option<InputSocket>, buffer: &mut [u8]) {
    let Some((read, _)) = socket else {
        return pending().await;
    };
    drain_read(read, buffer).await;
}

async fn drain_read(read: &mut ReadHalf<AttachStream>, buffer: &mut [u8]) {
    while matches!(read.read(buffer).await, Ok(count) if count > 0) {}
}

pub(crate) async fn write_input(socket: &mut InputSocket, scratch: &mut [u8], bytes: &[u8]) -> bool {
    let (read, write) = socket;
    tokio::select! {
        result = timeout(WRITE_TIMEOUT, write.write_all(bytes)) => matches!(result, Ok(Ok(()))),
        () = drain_read(read, scratch) => false,
    }
}

async fn input(
    service: &Service,
    run: Run,
    expected: &TerminalTarget,
    socket: &mut Option<InputSocket>,
    scratch: &mut [u8],
    request: proto::Input,
) -> Result<Event, StreamError> {
    if request.data.is_empty() || request.data.len() > MAX_INPUT {
        return Err(invalid("Docker 终端输入字节数超出支持范围"));
    }
    let guard = service
        .terminal_guard()
        .map_err(|error| error.into_stream())?;
    // 本插件的同容器启停与这个短操作互斥。外部 Engine 操作则以前后 inspect 核对。
    let target = service
        .terminal_target_locked(&guard, run.instance, run.id)
        .await
        .map_err(|error| error.into_stream())?;
    require_same(expected, &target)?;
    if socket.is_none() {
        let attached = target
            .engine
            .attach(&target.container_id, true)
            .await
            .map_err(|error| unavailable(format!("打开 Docker 终端输入失败：{error}")))?;
        let current = service
            .terminal_target_locked(&guard, run.instance, run.id)
            .await
            .map_err(|error| error.into_stream())?;
        require_same(&target, &current)?;
        *socket = Some(tokio::io::split(attached));
    }
    let socket = socket.as_mut().expect("已校验 Docker 输入连接");
    let uncertain = || unavailable("无法确认输入已完整写入原 Docker 终端；不会重新发送");
    if !write_input(socket, scratch, &request.data).await {
        return Err(uncertain());
    }
    // 只在实际全部字节成功写入、且检查仍为原启动时回执。任何失败都不重放。
    let current = service
        .terminal_target_locked(&guard, run.instance, run.id)
        .await
        .map_err(|_| uncertain())?;
    require_same(&target, &current).map_err(|_| uncertain())?;
    Ok(Event::AcceptedInputId(request.id))
}

async fn resize(
    service: &Service,
    run: Run,
    expected: &TerminalTarget,
    request: proto::Resize,
) -> Event {
    let result = apply_resize(service, run, expected, &request).await;
    let (applied, cols, rows, error) = match result {
        Ok(()) => (true, request.cols, request.rows, String::new()),
        Err(error) => (false, 0, 0, error.message),
    };
    Event::Resized(proto::Resized {
        id: request.id,
        applied,
        cols,
        rows,
        error,
    })
}

async fn apply_resize(
    service: &Service,
    run: Run,
    expected: &TerminalTarget,
    request: &proto::Resize,
) -> Result<(), StreamError> {
    if !(1..=MAX_SIZE).contains(&request.cols) || !(1..=MAX_SIZE).contains(&request.rows) {
        return Err(invalid("Docker 终端尺寸超出支持范围"));
    }
    let guard = service
        .terminal_guard()
        .map_err(|error| error.into_stream())?;
    let target = service
        .terminal_target_locked(&guard, run.instance, run.id)
        .await
        .map_err(|error| error.into_stream())?;
    require_same(expected, &target)?;
    let resized = target
        .engine
        .resize(
            &target.container_id,
            request.rows as u16,
            request.cols as u16,
        )
        .await;
    let uncertain = || unavailable("无法确认原 Docker 终端的尺寸调整结果；不会重新发送");
    let current = service
        .terminal_target_locked(&guard, run.instance, run.id)
        .await
        .map_err(|_| uncertain())?;
    require_same(&target, &current).map_err(|_| uncertain())?;
    resized.map_err(|error| unavailable(format!("Docker Engine 未确认尺寸调整成功：{error}")))
}

fn require_same(original: &TerminalTarget, current: &TerminalTarget) -> Result<(), StreamError> {
    if !original.active
        || !current.active
        || original.container_id != current.container_id
        || original.started_at != current.started_at
    {
        Err(unavailable(
            "原 Docker 运行已结束或启动身份已变化，未向新代次派发控制",
        ))
    } else {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn control_ids_reject_repeats_zero_and_regressions() {
        assert_eq!(next_id(0, 1).unwrap(), 1);
        assert_eq!(next_id(1, 5).unwrap(), 5);
        assert!(next_id(0, 0).is_err());
        assert!(next_id(5, 5).is_err());
        assert!(next_id(5, 4).is_err());
    }
}
