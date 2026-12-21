use super::*;
use windows_sys::Win32::{
    Foundation::GENERIC_WRITE, Storage::FileSystem::ReadFile,
    System::Pipes::SetNamedPipeHandleState,
};

pub(in crate::platform::windows) fn write_input(
    process: &OwnedHandle,
    job: &OwnedHandle,
    bytes: &[u8],
    deadline: Instant,
) -> io::Result<StdinWrite> {
    let line = std::str::from_utf8(bytes).map_err(io::Error::other)?;
    let input = prepare(bytes).map_err(|e| io::Error::other(format!("控制台命令未发送：{e:#}")))?;
    if Instant::now() >= deadline {
        return Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "已超时，控制台命令未发送",
        ));
    }
    let (helper, reader) = launch(process, job, Some(&input))
        .map_err(|e| io::Error::other(format!("控制台命令未发送：{e:#}")))?;
    match wait(
        helper,
        reader,
        deadline.saturating_duration_since(Instant::now()),
    ) {
        Ok(Reply::Events(n)) => confirmed(line, n),
        Ok(Reply::Refused(reason)) => Err(io::Error::other(format!(
            "控制台命令未发送：{reason}；请核对运行后重试"
        ))),
        Ok(Reply::Sent) => Ok(StdinWrite::Unknown("控制台输入回执类型不匹配".into())),
        Err(e) => Ok(StdinWrite::Unknown(format!("{e:#}"))),
    }
}

// 命令可能含敏感值，不进入命令行或环境。启动前一次写完，避免等待辅助进程读管道。
fn prepare(bytes: &[u8]) -> Result<OwnedHandle> {
    let (reader, writer) = pipe(
        &SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            bInheritHandle: 1,
            ..Default::default()
        },
        true,
    )?;
    check(
        unsafe { SetNamedPipeHandleState(raw(&writer), &PIPE_NOWAIT, null(), null()) },
        "无法设置控制台命令管道为非阻塞",
    )?;
    ensure!(
        write_pipe(&writer, bytes)? == bytes.len(),
        "控制台命令管道容量不足"
    );
    Ok(reader)
}

fn confirmed(line: &str, events: usize) -> io::Result<StdinWrite> {
    if events == 0 {
        return Err(io::Error::other("控制台未接受任何按键，请核对原运行后重试"));
    }
    // 每个 UTF-16 单元一对按下/抬起。截在按键对或代理项内时不能声称写入了完整字符。
    let mut count = 0;
    for (offset, ch) in line.char_indices() {
        count += ch.len_utf16() * 2;
        if count == events {
            let bytes = offset + ch.len_utf8();
            return Ok(if bytes == line.len() {
                StdinWrite::Bytes(bytes)
            } else {
                StdinWrite::Partial(bytes)
            });
        }
    }
    Ok(StdinWrite::Unknown(format!(
        "控制台返回了无法换算为完整字符的按键数 {events}"
    )))
}

pub(super) fn read_keys(reader: HANDLE) -> Result<Vec<INPUT_RECORD>> {
    let mut bytes = [0u8; 4096];
    let mut n = 0;
    check(
        unsafe {
            ReadFile(
                reader,
                bytes.as_mut_ptr(),
                bytes.len() as u32,
                &mut n,
                null_mut(),
            )
        },
        "无法读取控制台命令",
    )?;
    let text = std::str::from_utf8(&bytes[..n as usize])?
        .strip_suffix('\n')
        .context("控制台命令不完整")?;
    ensure!(
        !text.is_empty() && !text.contains(['\0', '\r', '\n']),
        "控制台命令不是单行"
    );
    let mut keys = Vec::with_capacity(n as usize * 2);
    for unit in text.encode_utf16().chain([13]) {
        for down in [1, 0] {
            keys.push(INPUT_RECORD {
                EventType: KEY_EVENT as u16,
                Event: INPUT_RECORD_0 {
                    KeyEvent: KEY_EVENT_RECORD {
                        bKeyDown: down,
                        wRepeatCount: 1,
                        wVirtualKeyCode: if unit == 13 { 13 } else { 0 },
                        wVirtualScanCode: if unit == 13 { 0x1c } else { 0 },
                        uChar: KEY_EVENT_RECORD_0 { UnicodeChar: unit },
                        dwControlKeyState: 0,
                    },
                },
            });
        }
    }
    Ok(keys)
}

pub(super) fn open() -> Result<OwnedHandle> {
    owned(unsafe {
        CreateFileW(
            wide(OsStr::new("CONIN$")).as_ptr(),
            GENERIC_READ | GENERIC_WRITE,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            null(),
            OPEN_EXISTING,
            FILE_ATTRIBUTE_NORMAL,
            null_mut(),
        )
    })
    .context("无法打开原运行的控制台输入缓冲区")
}

pub(super) fn inject(input: &OwnedHandle, keys: &[INPUT_RECORD]) -> Result<u32> {
    let mut n = 0;
    check(
        unsafe { WriteConsoleInputW(raw(input), keys.as_ptr(), keys.len() as u32, &mut n) },
        "Windows 写入控制台按键失败",
    )?;
    ensure!(n as usize <= keys.len(), "系统返回的按键数超出请求长度");
    Ok(EVENTS + n)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn partial_ack_counts_only_complete_utf8_characters() {
        let line = "测🙂\n";
        assert!(confirmed(line, 0).is_err());
        assert!(matches!(
            confirmed(line, 2).unwrap(),
            StdinWrite::Partial(3)
        ));
        assert!(matches!(
            confirmed(line, 6).unwrap(),
            StdinWrite::Partial(7)
        ));
        assert!(matches!(confirmed(line, 8).unwrap(), StdinWrite::Bytes(8)));
        for n in [1, 4, 7, 10] {
            assert!(matches!(
                confirmed(line, n).unwrap(),
                StdinWrite::Unknown(_)
            ));
        }
    }
}
