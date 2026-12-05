use anstream::{
    AutoStream, ColorChoice,
    stream::{AsLockedWrite, RawStream},
};
use chrono::DateTime;
use std::io::{self, Write};

pub fn with_stdout<T>(write: impl FnOnce(&mut dyn Write, bool) -> T) -> T {
    with_stream(io::stdout().lock(), write)
}

pub(crate) fn write_stderr(line: &[u8]) -> io::Result<()> {
    with_stream(io::stderr().lock(), |output, color| {
        write_lines(output, line, color)
    })
}

fn with_stream<S: RawStream + AsLockedWrite, T>(
    mut stream: S,
    write: impl FnOnce(&mut dyn Write, bool) -> T,
) -> T {
    let choice = if stream.is_terminal() && std::env::var_os("NO_COLOR").is_none() {
        AutoStream::choice(&stream)
    } else {
        ColorChoice::Never
    };
    if choice == ColorChoice::Never {
        write(&mut stream, false)
    } else {
        write(&mut AutoStream::new(stream, choice), true)
    }
}

// 只装饰归档格式固定位置的级别标记；消息及无关行不参与匹配。
pub fn write_lines(output: &mut dyn Write, bytes: &[u8], color: bool) -> io::Result<()> {
    if !color {
        return output.write_all(bytes);
    }
    let mut rendered = Vec::new();
    for line in bytes.split_inclusive(|&byte| byte == b'\n') {
        if let Some((start, end, code)) = level_style(line) {
            rendered.clear();
            rendered.extend_from_slice(&line[..start]);
            rendered.extend_from_slice(code);
            rendered.extend_from_slice(&line[start..end]);
            rendered.extend_from_slice(b"\x1b[0m");
            rendered.extend_from_slice(&line[end..]);
            output.write_all(&rendered)?;
        } else {
            output.write_all(line)?;
        }
    }
    Ok(())
}

fn level_style(line: &[u8]) -> Option<(usize, usize, &'static [u8])> {
    let start = line.iter().position(|&byte| byte == b' ')? + 1;
    let end = start + line[start..].iter().position(|&byte| byte == b' ')?;
    let code: &[u8] = match &line[start..end] {
        b"TRACE" => b"\x1b[90m",
        b"DEBUG" => b"\x1b[36m",
        b"INFO" => b"\x1b[32m",
        b"WARN" => b"\x1b[33m",
        b"ERROR" => b"\x1b[31m",
        _ => return None,
    };
    let timestamp = std::str::from_utf8(&line[..start - 1]).ok()?;
    DateTime::parse_from_rfc3339(timestamp).ok()?;
    Some((start, end, code))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn colors_only_the_level_label_for_all_five_levels() -> io::Result<()> {
        for (label, sgr) in [
            ("TRACE", 90),
            ("DEBUG", 36),
            ("INFO", 32),
            ("WARN", 33),
            ("ERROR", 31),
        ] {
            let line = format!("2026-12-05T20:00:00+08:00 {label} agent worker says WARN\n");
            let mut output = Vec::new();
            write_lines(&mut output, line.as_bytes(), true)?;
            assert_eq!(
                output,
                format!(
                    "2026-12-05T20:00:00+08:00 \x1b[{sgr}m{label}\x1b[0m agent worker says WARN\n"
                )
                .as_bytes()
            );
        }
        Ok(())
    }

    #[test]
    fn preserves_non_log_lines_and_disabled_output_byte_for_byte() -> io::Result<()> {
        let other = b"unstructured WARN other\r\n\xff WARN invalid\n2026-12-05T20:00:00+08:00 CUSTOM worker INFO\n";
        let valid = b"2026-12-05T20:00:00+08:00 ERROR worker first\n";
        let mut output = Vec::new();
        write_lines(&mut output, other, true)?;
        assert_eq!(output, other);
        let input = [other.as_slice(), valid].concat();
        output.clear();
        write_lines(&mut output, &input, false)?;
        assert_eq!(output, input);
        Ok(())
    }
}
