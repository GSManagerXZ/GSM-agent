use anyhow::{Result, bail};
use std::{
    fmt,
    io::{self, IsTerminal, Write},
};

pub(crate) fn discard_pending_input() -> Result<()> {
    #[cfg(target_os = "linux")]
    let ok = unsafe { libc::tcflush(libc::STDIN_FILENO, libc::TCIFLUSH) == 0 };
    #[cfg(windows)]
    let ok = unsafe {
        use windows_sys::Win32::System::Console::{
            FlushConsoleInputBuffer, GetStdHandle, STD_INPUT_HANDLE,
        };
        FlushConsoleInputBuffer(GetStdHandle(STD_INPUT_HANDLE)) != 0
    };
    if !ok {
        bail!(
            "无法清理等待期间输入的按键；请从本机交互终端重新开始确认：{}",
            io::Error::last_os_error()
        );
    }
    Ok(())
}

#[derive(Clone, Copy, Debug)]
pub struct Theme {
    pub terminal: bool,
    pub interactive: bool,
    pub color: bool,
}

impl Theme {
    pub fn detect() -> Self {
        let terminal = io::stdin().is_terminal() && io::stdout().is_terminal();
        let dumb = std::env::var_os("TERM").as_deref() == Some(std::ffi::OsStr::new("dumb"));
        let vt = terminal && !dumb && enable_vt();
        let color = vt && std::env::var_os("NO_COLOR").is_none();
        Self {
            terminal,
            interactive: vt,
            color,
        }
    }

    #[cfg(test)]
    pub const fn plain() -> Self {
        Self {
            terminal: false,
            interactive: false,
            color: false,
        }
    }

    fn paint(&self, code: &str, text: impl fmt::Display) -> String {
        if self.color {
            format!("\x1b[{code}m{text}\x1b[0m")
        } else {
            text.to_string()
        }
    }

    pub fn bold(&self, text: impl fmt::Display) -> String {
        self.paint("1", text)
    }

    pub fn cyan_bold(&self, text: impl fmt::Display) -> String {
        self.paint("1;36", text)
    }

    pub fn cyan(&self, text: impl fmt::Display) -> String {
        self.paint("36", text)
    }

    pub fn green_bold(&self, text: impl fmt::Display) -> String {
        self.paint("1;32", text)
    }

    pub fn yellow_bold(&self, text: impl fmt::Display) -> String {
        self.paint("1;33", text)
    }

    pub fn yellow(&self, text: impl fmt::Display) -> String {
        self.paint("33", text)
    }

    pub fn red_bold(&self, text: impl fmt::Display) -> String {
        self.paint("1;31", text)
    }

    pub fn red(&self, text: impl fmt::Display) -> String {
        self.paint("31", text)
    }

    pub fn muted(&self, text: impl fmt::Display) -> String {
        self.paint("90", text)
    }

    pub fn banner(&self, title: &str, subtitle: Option<&str>) {
        let line = "============================================================";
        println!();
        println!("{}", self.cyan(line));
        match subtitle {
            Some(sub) => println!(
                "  {}  {}",
                self.cyan_bold(visible(title)),
                self.muted(visible(sub))
            ),
            None => println!("  {}", self.cyan_bold(visible(title))),
        }
        println!("{}", self.cyan(line));
    }

    pub fn section(&self, title: &str) {
        println!("\n{} {}", self.cyan_bold("::"), self.bold(visible(title)));
    }

    pub fn kv(&self, label: &str, value: impl fmt::Display) {
        let padded = pad_label(label, 14);
        println!("  {} {}", self.muted(padded), value);
    }

    pub fn success(&self, text: impl fmt::Display) {
        println!(
            "{} {}",
            self.green_bold("[完成]"),
            visible_multiline(&text.to_string())
        );
    }

    pub fn info(&self, text: impl fmt::Display) {
        println!(
            "{} {}",
            self.cyan_bold("[提示]"),
            visible_multiline(&text.to_string())
        );
    }

    pub fn warn(&self, text: impl fmt::Display) {
        println!(
            "{} {}",
            self.yellow_bold("[注意]"),
            visible_multiline(&text.to_string())
        );
    }

    pub fn error(&self, text: impl fmt::Display) {
        eprintln!(
            "{} {}",
            self.red_bold("[错误]"),
            visible_multiline(&text.to_string())
        );
    }
}

pub fn visible(value: &str) -> String {
    value
        .chars()
        .map(|ch| if ch.is_control() { '\u{FFFD}' } else { ch })
        .collect()
}

pub fn visible_multiline(value: &str) -> String {
    value.lines().map(visible).collect::<Vec<_>>().join("\n")
}

/// 保守显示宽度估算：ASCII 记 1 列，非 ASCII 统一记 2 列，确保在任何中英文字体下均不发生意外折行。
pub fn display_width(text: &str) -> usize {
    text.chars()
        .map(|ch| if ch.is_ascii() { 1 } else { 2 })
        .sum()
}

pub fn pad_label(label: &str, target_cols: usize) -> String {
    let clean = format!("{}：", visible(label));
    let width = display_width(&clean);
    if width >= target_cols {
        clean
    } else {
        format!("{clean}{}", " ".repeat(target_cols - width))
    }
}

pub fn clip_plain(text: &str, max_cols: usize) -> String {
    let clean = visible(text);
    if max_cols < 4 {
        return String::new();
    }
    if display_width(&clean) <= max_cols {
        return clean;
    }
    let budget = max_cols - 3;
    let mut used = 0;
    let mut out = String::new();
    for ch in clean.chars() {
        let w = if ch.is_ascii() { 1 } else { 2 };
        if used + w > budget {
            break;
        }
        used += w;
        out.push(ch);
    }
    out.push_str("...");
    out
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Key {
    Up,
    Down,
    Left,
    Right,
    Home,
    End,
    PageUp,
    PageDown,
    Enter,
    Backspace,
    Space,
    Tab,
    Esc,
    Char(char),
    Interrupt,
    Eof,
}

pub struct LiveRegion {
    rendered_lines: usize,
    cursor_hidden: bool,
}

impl LiveRegion {
    pub fn new() -> Self {
        let mut stdout = io::stdout().lock();
        let cursor_hidden = stdout
            .write_all(b"\x1b[?25l")
            .and_then(|()| stdout.flush())
            .is_ok();
        Self {
            rendered_lines: 0,
            cursor_hidden,
        }
    }

    pub fn draw(&mut self, lines: &[String]) -> io::Result<()> {
        let mut buf = String::with_capacity(lines.len() * 96);
        if self.rendered_lines > 0 {
            buf.push_str(&format!("\r\x1b[{}A", self.rendered_lines));
        }
        for line in lines {
            buf.push_str("\x1b[2K");
            buf.push_str(line);
            buf.push('\n');
        }
        if self.rendered_lines > lines.len() {
            let extra = self.rendered_lines - lines.len();
            for _ in 0..extra {
                buf.push_str("\x1b[2K\n");
            }
            buf.push_str(&format!("\x1b[{extra}A"));
        }
        let mut stdout = io::stdout().lock();
        stdout.write_all(buf.as_bytes())?;
        stdout.flush()?;
        self.rendered_lines = lines.len();
        Ok(())
    }

    pub fn clear(&mut self) -> io::Result<()> {
        if self.rendered_lines == 0 {
            self.restore_cursor();
            return Ok(());
        }
        let mut buf = format!("\r\x1b[{}A", self.rendered_lines);
        for _ in 0..self.rendered_lines {
            buf.push_str("\x1b[2K\n");
        }
        buf.push_str(&format!("\x1b[{}A", self.rendered_lines));
        if self.cursor_hidden {
            buf.push_str("\x1b[?25h");
            self.cursor_hidden = false;
        }
        self.rendered_lines = 0;
        let mut stdout = io::stdout().lock();
        stdout.write_all(buf.as_bytes())?;
        stdout.flush()
    }

    fn restore_cursor(&mut self) {
        if self.cursor_hidden {
            let mut stdout = io::stdout().lock();
            let _ = stdout.write_all(b"\x1b[?25h");
            let _ = stdout.flush();
            self.cursor_hidden = false;
        }
    }
}

impl Drop for LiveRegion {
    fn drop(&mut self) {
        self.restore_cursor();
    }
}

pub fn term_size() -> (usize, usize) {
    let (cols, rows) = raw_term_size().unwrap_or((88, 26));
    (cols.clamp(48, 220), rows.clamp(14, 100))
}

#[cfg(windows)]
fn enable_vt() -> bool {
    use windows_sys::Win32::System::Console::{
        ENABLE_VIRTUAL_TERMINAL_PROCESSING, GetConsoleMode, GetStdHandle, STD_OUTPUT_HANDLE,
        SetConsoleMode,
    };
    let mut mode = 0;
    unsafe {
        let handle = GetStdHandle(STD_OUTPUT_HANDLE);
        GetConsoleMode(handle, &mut mode) != 0
            && SetConsoleMode(handle, mode | ENABLE_VIRTUAL_TERMINAL_PROCESSING) != 0
    }
}

#[cfg(not(windows))]
fn enable_vt() -> bool {
    true
}

#[cfg(windows)]
fn raw_term_size() -> Option<(usize, usize)> {
    use std::mem::zeroed;
    use windows_sys::Win32::System::Console::{
        CONSOLE_SCREEN_BUFFER_INFO, GetConsoleScreenBufferInfo, GetStdHandle, STD_OUTPUT_HANDLE,
    };
    unsafe {
        let handle = GetStdHandle(STD_OUTPUT_HANDLE);
        let mut info: CONSOLE_SCREEN_BUFFER_INFO = zeroed();
        if GetConsoleScreenBufferInfo(handle, &mut info) == 0 {
            return None;
        }
        let cols = (info.srWindow.Right - info.srWindow.Left + 1).max(1) as usize;
        let rows = (info.srWindow.Bottom - info.srWindow.Top + 1).max(1) as usize;
        Some((cols, rows))
    }
}

#[cfg(not(windows))]
fn raw_term_size() -> Option<(usize, usize)> {
    unsafe {
        let mut ws: libc::winsize = std::mem::zeroed();
        if libc::ioctl(libc::STDOUT_FILENO, libc::TIOCGWINSZ, &mut ws) == 0
            && ws.ws_col > 0
            && ws.ws_row > 0
        {
            Some((ws.ws_col as usize, ws.ws_row as usize))
        } else {
            None
        }
    }
}

#[cfg(windows)]
pub struct InputSession {
    high_surrogate: Option<u16>,
}

#[cfg(windows)]
impl InputSession {
    pub fn open() -> Result<Self> {
        Ok(Self {
            high_surrogate: None,
        })
    }

    pub fn finish(self) {}

    pub fn next_key(&mut self) -> Result<Key> {
        use std::mem::zeroed;
        use windows_sys::Win32::{
            Foundation::INVALID_HANDLE_VALUE,
            System::Console::{
                GetStdHandle, INPUT_RECORD, KEY_EVENT, ReadConsoleInputW, STD_INPUT_HANDLE,
            },
        };
        const VK_TAB: u16 = 0x09;
        const VK_RETURN: u16 = 0x0D;
        const VK_ESCAPE: u16 = 0x1B;
        const VK_SPACE: u16 = 0x20;
        const VK_PRIOR: u16 = 0x21;
        const VK_NEXT: u16 = 0x22;
        const VK_END: u16 = 0x23;
        const VK_HOME: u16 = 0x24;
        const VK_LEFT: u16 = 0x25;
        const VK_UP: u16 = 0x26;
        const VK_RIGHT: u16 = 0x27;
        const VK_DOWN: u16 = 0x28;

        let handle = unsafe { GetStdHandle(STD_INPUT_HANDLE) };
        if handle.is_null() || handle == INVALID_HANDLE_VALUE {
            bail!("无法获取 Windows 控制台输入句柄");
        }

        loop {
            let mut record: INPUT_RECORD = unsafe { zeroed() };
            let mut count: u32 = 0;
            let ok = unsafe { ReadConsoleInputW(handle, &mut record, 1, &mut count) };
            if ok == 0 || count == 0 {
                return Ok(Key::Eof);
            }
            if u32::from(record.EventType) != KEY_EVENT {
                continue;
            }
            let key = unsafe { record.Event.KeyEvent };
            if key.bKeyDown == 0 {
                continue;
            }
            let ch = unsafe { key.uChar.UnicodeChar };
            if ch == 0x03 {
                return Ok(Key::Interrupt);
            }
            if matches!(ch, 0x04 | 0x1a) {
                return Ok(Key::Eof);
            }
            match key.wVirtualKeyCode {
                0x08 => return Ok(Key::Backspace),
                VK_UP => return Ok(Key::Up),
                VK_DOWN => return Ok(Key::Down),
                VK_LEFT => return Ok(Key::Left),
                VK_RIGHT => return Ok(Key::Right),
                VK_HOME => return Ok(Key::Home),
                VK_END => return Ok(Key::End),
                VK_PRIOR => return Ok(Key::PageUp),
                VK_NEXT => return Ok(Key::PageDown),
                VK_RETURN => return Ok(Key::Enter),
                VK_ESCAPE => return Ok(Key::Esc),
                VK_TAB => return Ok(Key::Tab),
                VK_SPACE => return Ok(Key::Space),
                _ => {}
            }
            if (0xD800..=0xDBFF).contains(&ch) {
                self.high_surrogate = Some(ch);
                continue;
            }
            if (0xDC00..=0xDFFF).contains(&ch) {
                if let Some(high) = self.high_surrogate.take() {
                    let scalar =
                        0x10000 + (((u32::from(high) - 0xD800) << 10) | (u32::from(ch) - 0xDC00));
                    if let Some(decoded) = char::from_u32(scalar) {
                        return Ok(Key::Char(decoded));
                    }
                }
                continue;
            }
            self.high_surrogate = None;
            if ch >= 0x20
                && let Some(decoded) = char::from_u32(u32::from(ch))
            {
                if decoded == ' ' {
                    return Ok(Key::Space);
                }
                return Ok(Key::Char(decoded));
            }
        }
    }
}

#[cfg(not(windows))]
pub struct InputSession {
    original: libc::termios,
    active: bool,
}

#[cfg(not(windows))]
impl InputSession {
    pub fn open() -> Result<Self> {
        unsafe {
            let mut original: libc::termios = std::mem::zeroed();
            if libc::tcgetattr(libc::STDIN_FILENO, &mut original) != 0 {
                bail!("无法读取终端输入模式：{}", io::Error::last_os_error());
            }
            let mut raw = original;
            raw.c_lflag &= !(libc::ICANON | libc::ECHO | libc::ISIG);
            raw.c_cc[libc::VMIN] = 1;
            raw.c_cc[libc::VTIME] = 0;
            if libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &raw) != 0 {
                bail!("无法切换交互终端模式：{}", io::Error::last_os_error());
            }
            Ok(Self {
                original,
                active: true,
            })
        }
    }

    pub fn finish(mut self) {
        self.restore();
    }

    fn restore(&mut self) {
        if self.active {
            unsafe {
                let _ = libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &self.original);
            }
            self.active = false;
        }
    }

    pub fn next_key(&mut self) -> Result<Key> {
        loop {
            let Some(first) = read_byte()? else {
                return Ok(Key::Eof);
            };
            if let Some(key) = decode_stream_key(first, poll_byte)? {
                return Ok(key);
            }
        }
    }
}

#[cfg(not(windows))]
impl Drop for InputSession {
    fn drop(&mut self) {
        self.restore();
    }
}

#[cfg(not(windows))]
fn read_byte() -> Result<Option<u8>> {
    let mut byte = 0u8;
    loop {
        let n = unsafe { libc::read(libc::STDIN_FILENO, (&mut byte as *mut u8).cast(), 1) };
        if n == 1 {
            return Ok(Some(byte));
        }
        if n == 0 {
            return Ok(None);
        }
        let err = io::Error::last_os_error();
        if err.kind() == io::ErrorKind::Interrupted {
            continue;
        }
        return Err(err.into());
    }
}

#[cfg(not(windows))]
fn poll_byte(timeout_ms: i32) -> Result<Option<u8>> {
    let mut pfd = libc::pollfd {
        fd: libc::STDIN_FILENO,
        events: libc::POLLIN,
        revents: 0,
    };
    let ready = unsafe { libc::poll(&mut pfd, 1, timeout_ms) };
    if ready <= 0 {
        return Ok(None);
    }
    read_byte()
}

#[cfg(any(not(windows), test))]
fn decode_stream_key(
    first: u8,
    mut poll_next: impl FnMut(i32) -> Result<Option<u8>>,
) -> Result<Option<Key>> {
    match first {
        0x03 => Ok(Some(Key::Interrupt)),
        0x04 => Ok(Some(Key::Eof)),
        0x08 | 0x7f => Ok(Some(Key::Backspace)),
        b'\r' | b'\n' => Ok(Some(Key::Enter)),
        b' ' => Ok(Some(Key::Space)),
        b'\t' => Ok(Some(Key::Tab)),
        0x1B => parse_escape_sequence(&mut poll_next).map(Some),
        byte if byte < 0x20 || byte == 0x7F => Ok(None),
        byte => decode_utf8_char(byte, &mut poll_next).map(Some),
    }
}

#[cfg(any(not(windows), test))]
fn parse_escape_sequence(poll_next: &mut impl FnMut(i32) -> Result<Option<u8>>) -> Result<Key> {
    let Some(second) = poll_next(35)? else {
        return Ok(Key::Esc);
    };
    match second {
        b'[' => {
            let Some(third) = poll_next(35)? else {
                return Ok(Key::Esc);
            };
            match third {
                b'A' => Ok(Key::Up),
                b'B' => Ok(Key::Down),
                b'C' => Ok(Key::Right),
                b'D' => Ok(Key::Left),
                b'H' => Ok(Key::Home),
                b'F' => Ok(Key::End),
                b'0'..=b'9' => {
                    let mut params = vec![third];
                    while let Some(next) = poll_next(35)? {
                        if next.is_ascii_digit() || next == b';' {
                            params.push(next);
                            if params.len() > 16 {
                                break;
                            }
                        } else {
                            return Ok(match next {
                                b'A' => Key::Up,
                                b'B' => Key::Down,
                                b'C' => Key::Right,
                                b'D' => Key::Left,
                                b'H' => Key::Home,
                                b'F' => Key::End,
                                b'~' => match params.as_slice() {
                                    b"1" | b"7" => Key::Home,
                                    b"4" | b"8" => Key::End,
                                    b"5" => Key::PageUp,
                                    b"6" => Key::PageDown,
                                    _ => Key::Esc,
                                },
                                _ => Key::Esc,
                            });
                        }
                    }
                    Ok(Key::Esc)
                }
                _ => Ok(Key::Esc),
            }
        }
        b'O' => match poll_next(35)? {
            Some(b'A') => Ok(Key::Up),
            Some(b'B') => Ok(Key::Down),
            Some(b'C') => Ok(Key::Right),
            Some(b'D') => Ok(Key::Left),
            Some(b'H') => Ok(Key::Home),
            Some(b'F') => Ok(Key::End),
            _ => Ok(Key::Esc),
        },
        _ => Ok(Key::Esc),
    }
}

#[cfg(any(not(windows), test))]
fn decode_utf8_char(
    first: u8,
    poll_next: &mut impl FnMut(i32) -> Result<Option<u8>>,
) -> Result<Key> {
    let len = if first < 0x80 {
        1
    } else if first & 0xE0 == 0xC0 {
        2
    } else if first & 0xF0 == 0xE0 {
        3
    } else if first & 0xF8 == 0xF0 {
        4
    } else {
        return Ok(Key::Esc);
    };
    let mut buf = [0u8; 4];
    buf[0] = first;
    for slot in buf.iter_mut().take(len).skip(1) {
        let Some(next) = poll_next(25)? else {
            return Ok(Key::Esc);
        };
        *slot = next;
    }
    match std::str::from_utf8(&buf[..len])
        .ok()
        .and_then(|s| s.chars().next())
    {
        Some(ch) => Ok(Key::Char(ch)),
        None => Ok(Key::Esc),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;

    fn decode_bytes(bytes: &[u8]) -> Result<Option<Key>> {
        let mut queue: VecDeque<u8> = bytes.iter().copied().collect();
        let first = queue.pop_front().expect("non-empty test sequence");
        decode_stream_key(first, |_| Ok(queue.pop_front()))
    }

    #[test]
    fn parses_standard_and_keypad_arrow_escape_sequences_and_keys() -> Result<()> {
        assert_eq!(decode_bytes(b"\x1b[A")?, Some(Key::Up));
        assert_eq!(decode_bytes(b"\x1b[B")?, Some(Key::Down));
        assert_eq!(decode_bytes(b"\x1b[C")?, Some(Key::Right));
        assert_eq!(decode_bytes(b"\x1b[D")?, Some(Key::Left));
        assert_eq!(decode_bytes(b"\x1bOA")?, Some(Key::Up));
        assert_eq!(decode_bytes(b"\x1bOB")?, Some(Key::Down));
        assert_eq!(decode_bytes(b"\x1bOC")?, Some(Key::Right));
        assert_eq!(decode_bytes(b"\x1bOD")?, Some(Key::Left));
        assert_eq!(decode_bytes(b"\x1b[1;5C")?, Some(Key::Right));
        assert_eq!(decode_bytes(b"\x1b[5~")?, Some(Key::PageUp));
        assert_eq!(decode_bytes(b"\x1b[6~")?, Some(Key::PageDown));
        assert_eq!(decode_bytes(b"\x1b[1~")?, Some(Key::Home));
        assert_eq!(decode_bytes(b"\x1b[4~")?, Some(Key::End));
        assert_eq!(decode_bytes(b"\x1b")?, Some(Key::Esc));
        assert_eq!(decode_bytes(b"\x04")?, Some(Key::Eof));
        assert_eq!(decode_bytes(b"\x7f")?, Some(Key::Backspace));
        assert_eq!(decode_bytes(b" ")?, Some(Key::Space));
        assert_eq!(decode_bytes(b"\r")?, Some(Key::Enter));
        assert_eq!(decode_bytes("是".as_bytes())?, Some(Key::Char('是')));
        Ok(())
    }
}
