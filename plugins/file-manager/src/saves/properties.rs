use crate::archive::paths::windows_alias;
use anyhow::{Context, Result, ensure};

pub(super) fn safe(name: &str) -> Result<()> {
    ensure!(
        !name.trim().is_empty()
            && name.len() <= 255
            && !name.contains(['/', '\\'])
            && !windows_alias(name),
        "level-name 必须是合法的单级目录名，不能包含路径、设备名或尾随空格"
    );
    ensure!(
        !matches!(
            name.to_ascii_lowercase().as_str(),
            ".gsm-mc-saves"
                | super::BACKUPS
                | "mods"
                | "plugins"
                | "server.properties"
                | "libraries"
                | "config"
                | "logs"
        ),
        "level-name 与管理库或服务端目录冲突"
    );
    Ok(())
}
fn unescape(s: &str) -> Result<String> {
    let mut units = Vec::new();
    let mut chars = s.encode_utf16();
    while let Some(c) = chars.next() {
        if c != 92 {
            units.push(c);
            continue;
        }
        let Some(c) = chars.next() else { break };
        units.push(match c {
            116 => 9,
            110 => 10,
            114 => 13,
            102 => 12,
            117 => {
                let mut code = 0;
                for _ in 0..4 {
                    let d = chars
                        .next()
                        .and_then(|x| char::from_u32(x.into()))
                        .and_then(|x| x.to_digit(16))
                        .context("Java Properties Unicode 转义无效")?;
                    code = code * 16 + d;
                }
                code as u16
            }
            other => other,
        });
    }
    Ok(String::from_utf16(&units)?)
}
const WS: [char; 3] = [' ', '\t', '\x0c'];
pub(super) fn parse(s: &str, bedrock: bool) -> Result<Option<String>> {
    let mut value = None;
    let mut line = String::new();
    let normalized = s
        .trim_start_matches('\u{feff}')
        .replace("\r\n", "\n")
        .replace('\r', "\n");
    for part in normalized.split('\n').chain(std::iter::once("")) {
        let part = part.trim_start_matches(WS);
        if line.is_empty() && part.starts_with(['#', '!']) {
            continue;
        }
        if bedrock {
            if let Some((key, v)) = part.split_once('=')
                && key.trim() == "level-name"
            {
                value = Some(v.trim().into());
            }
            continue;
        }
        line.push_str(part);
        if line.bytes().rev().take_while(|&x| x == 92).count() % 2 == 1 {
            line.pop();
            continue;
        }
        let mut escaped = false;
        let end = line
            .find(|c| {
                if escaped {
                    escaped = false;
                    return false;
                }
                escaped = c == '\\';
                WS.contains(&c) || matches!(c, '=' | ':')
            })
            .unwrap_or(line.len());
        if unescape(&line[..end])? == "level-name" {
            let tail = line[end..].trim_start_matches(WS);
            value = Some(unescape(
                tail.strip_prefix(['=', ':'])
                    .unwrap_or(tail)
                    .trim_start_matches(WS),
            )?);
        }
        line.clear();
    }
    Ok(value)
}
