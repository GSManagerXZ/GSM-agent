//! 有界 VDF 解析：只保留目标子树，其余输出流式丢弃。
use crate::steamcmd::Escape;
use serde::Serialize;
use std::{fmt, mem, num::NonZeroU32};

/// 正在收集的 `branches` 子树（含首尾花括号）的原始字节上限。
pub(crate) const SUBTREE_LIMIT: usize = 64 * 1024;
// 超长词元被截断后不可能匹配任何目标键名；子树内的超长词元同时触发体积上限。
const TOKEN_LIMIT: usize = SUBTREE_LIMIT;

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Branch {
    pub(crate) name: String,
    pub(crate) build_id: String,
    pub(crate) description: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) time_updated: Option<u64>,
    pub(crate) license_required: bool,
}

/// 分支子树超过上限；此时不返回任何分支，避免把半截列表当成完整结果。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Overflow;

impl fmt::Display for Overflow {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "Steam 应用元数据的分支子树超过 {SUBTREE_LIMIT} 字节上限，未返回分支列表"
        )
    }
}

/// 结构事件的接收方。`depth` 是事件所在对象的嵌套深度，顶层具名对象为 0。
trait Visitor {
    fn open(&mut self, name: Option<&[u8]>, depth: usize);
    fn pair(&mut self, key: &[u8], value: &[u8], depth: usize);
    /// 对象闭合后回到的深度。
    fn close(&mut self, depth: usize);
    /// 处于需要保留的子树内；读取器据此按原始字节累计体积。
    fn collecting(&self) -> bool {
        false
    }
    fn account(&mut self, _bytes: usize) {}
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Scan {
    Space,
    Quoted,
    Backslash,
}

/// 把字节流切成字符串和花括号；引号内的括号与转义不参与结构。
struct Reader<V: Visitor> {
    ansi: Escape,
    scan: Scan,
    text: Vec<u8>,
    key: Option<Vec<u8>>,
    value: bool,
    depth: usize,
    line_start: bool,
    token_line_start: bool,
    visitor: V,
}

impl<V: Visitor> Reader<V> {
    fn new(visitor: V) -> Self {
        Self {
            ansi: Escape::Text,
            scan: Scan::Space,
            text: Vec::new(),
            key: None,
            value: false,
            depth: 0,
            line_start: true,
            token_line_start: true,
            visitor,
        }
    }

    fn feed(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            let before = self.visitor.collecting();
            if before {
                self.visitor.account(1);
            }
            if !self.ansi.text(byte) {
                continue;
            }
            self.step(byte);
            if !before && self.visitor.collecting() {
                self.visitor.account(1);
            }
        }
    }

    fn step(&mut self, byte: u8) {
        match self.scan {
            Scan::Space => match byte {
                b'"' => {
                    self.text.clear();
                    self.scan = Scan::Quoted;
                    self.token_line_start = mem::take(&mut self.line_start);
                }
                b'{' => self.open(),
                b'}' => self.close(),
                b'\n' | b'\r' => self.line_start = true,
                b' ' | b'\t' => (),
                _ => self.line_start = false,
            },
            // 顶层前缀行里未闭合的引号在行尾结束，不吞掉后续内容。
            Scan::Quoted | Scan::Backslash if matches!(byte, b'\n' | b'\r') && self.depth == 0 => {
                self.scan = Scan::Space;
                self.line_start = true;
                self.string_end();
            }
            // 块内的换行来自终端折行（Windows 控制台按列宽换行）：忽略后继续读取同一词元，
            // 否则长描述之后的 pwdrequired 等字段会错位。
            Scan::Quoted | Scan::Backslash if matches!(byte, b'\n' | b'\r') => {
                self.line_start = true;
            }
            Scan::Quoted => match byte {
                b'"' => {
                    self.scan = Scan::Space;
                    self.line_start = false;
                    self.string_end();
                }
                b'\\' => self.scan = Scan::Backslash,
                byte if byte < 0x20 && byte != b'\t' => (),
                byte => self.push(byte),
            },
            Scan::Backslash => {
                self.scan = Scan::Quoted;
                self.push(match byte {
                    b'n' => b'\n',
                    b't' => b'\t',
                    b'r' => b'\r',
                    byte => byte,
                });
            }
        }
    }

    fn push(&mut self, byte: u8) {
        if self.text.len() < TOKEN_LIMIT {
            self.text.push(byte);
        }
    }

    fn string_end(&mut self) {
        let text = mem::take(&mut self.text);
        // 顶层行首的字符串总是键：前缀行里不成对的引号不会吞掉目标块名。
        if self.value && !(self.token_line_start && self.depth == 0) {
            self.value = false;
            match self.key.take() {
                Some(key) => {
                    self.visitor.pair(&key, &text, self.depth);
                    self.text = key;
                }
                None => self.text = text,
            }
            return;
        }
        self.key = Some(text);
        self.value = true;
    }

    fn open(&mut self) {
        self.line_start = false;
        let name = self.key.take();
        self.value = false;
        self.visitor.open(name.as_deref(), self.depth);
        self.depth = self.depth.saturating_add(1);
    }

    fn close(&mut self) {
        self.line_start = false;
        self.depth = self.depth.saturating_sub(1);
        self.key = None;
        self.value = false;
        self.visitor.close(self.depth);
    }
}

/// 目标为 `"<appId>" { "depots" { "branches" { ... } } }`，逐层下钻。
#[derive(Clone, Copy, PartialEq, Eq)]
enum Seek {
    App,
    Depots,
    Branches,
    Entry,
}

impl Seek {
    /// 当前容器的深度：只有在这一层打开的对象才可能是下一步目标，更深的内容属于嵌套对象。
    fn depth(self) -> usize {
        match self {
            Self::App => 0,
            Self::Depots => 1,
            Self::Branches => 2,
            Self::Entry => 3,
        }
    }

    fn at(depth: usize) -> Self {
        match depth {
            0 => Self::App,
            1 => Self::Depots,
            _ => Self::Branches,
        }
    }
}

#[derive(Default)]
struct Fields {
    build_id: Vec<u8>,
    description: Vec<u8>,
    time_updated: Option<u64>,
    pwdrequired: Vec<u8>,
    license_required: bool,
}

struct Entry {
    name: Vec<u8>,
    fields: Fields,
}

impl Entry {
    /// 需要密码的私有分支和缺少 buildid 的条目都不是可用的公开分支。
    fn finish(self) -> Option<Branch> {
        let fields = self.fields;
        let usable =
            !self.name.is_empty() && !fields.build_id.is_empty() && fields.pwdrequired != b"1";
        usable.then(|| Branch {
            name: text(&self.name),
            build_id: text(&fields.build_id),
            description: text(&fields.description),
            time_updated: fields.time_updated,
            license_required: fields.license_required,
        })
    }
}

struct Branches {
    app_id: Vec<u8>,
    seek: Seek,
    used: usize,
    entry: Option<Entry>,
    pending: Vec<Branch>,
    result: Vec<Branch>,
    /// 子树超过上限后置位；此后丢弃全部输入，`finish` 只返回错误。
    overflow: bool,
}

impl Visitor for Branches {
    fn open(&mut self, name: Option<&[u8]>, depth: usize) {
        if self.overflow || depth != self.seek.depth() {
            return;
        }
        match self.seek {
            Seek::App => {
                if name == Some(self.app_id.as_slice()) {
                    self.seek = Seek::Depots;
                }
            }
            Seek::Depots => {
                if name.is_some_and(|name| eq(name, b"depots")) {
                    self.seek = Seek::Branches;
                }
            }
            Seek::Branches => {
                if name.is_some_and(|name| eq(name, b"branches")) {
                    // 每棵子树从零累计，只记录完整闭合后的结果。
                    self.seek = Seek::Entry;
                    self.used = 0;
                    self.pending.clear();
                }
            }
            Seek::Entry => {
                self.entry = Some(Entry {
                    name: name.unwrap_or_default().to_vec(),
                    fields: Fields::default(),
                });
            }
        }
    }

    fn pair(&mut self, key: &[u8], value: &[u8], depth: usize) {
        // 条目对象在第 3 层打开，它的字段位于第 4 层；更深的键值属于嵌套对象。
        if self.overflow || self.seek != Seek::Entry || depth != Seek::Entry.depth() + 1 {
            return;
        }
        let Some(entry) = self.entry.as_mut() else {
            return;
        };
        let fields = &mut entry.fields;
        if eq(key, b"buildid") {
            fields.build_id = value.to_vec();
        } else if eq(key, b"description") {
            fields.description = value.to_vec();
        } else if eq(key, b"timeupdated") {
            fields.time_updated = seconds(value);
        } else if eq(key, b"pwdrequired") {
            fields.pwdrequired = value.to_vec();
        } else if eq(key, b"lcsrequired") {
            fields.license_required = value == b"1";
        }
    }

    fn close(&mut self, depth: usize) {
        let own = self.seek.depth();
        // 超限后丢弃全部输入；嵌套对象闭合后仍停留在当前层之下。
        if self.overflow || depth > own {
            return;
        }
        match self.seek {
            // 同层对象闭合不改变所处位置；depth 小于当前层说明容器本身已闭合。
            Seek::App | Seek::Depots | Seek::Branches if depth == own => (),
            Seek::App => (),
            Seek::Depots | Seek::Branches => self.seek = Seek::at(depth),
            Seek::Entry if depth == own => {
                let entry = self.entry.take();
                self.pending.extend(entry.and_then(Entry::finish));
            }
            Seek::Entry => {
                // 只有完整闭合且含有效分支的子树才替换上一次结果；
                // 条目尚未闭合就遇到上层括号时整棵子树作废，不保留半截列表。
                let complete = self.entry.take().is_none();
                if depth == own - 1 && complete && !self.pending.is_empty() {
                    self.result = mem::take(&mut self.pending);
                }
                self.pending.clear();
                self.seek = Seek::at(depth);
            }
        }
    }

    fn collecting(&self) -> bool {
        self.seek == Seek::Entry && !self.overflow
    }

    fn account(&mut self, bytes: usize) {
        self.used += bytes;
        if self.used > SUBTREE_LIMIT {
            self.overflow = true;
            self.entry = None;
            self.pending = Vec::new();
            self.result = Vec::new();
        }
    }
}

/// 从 `app_info_print` 的原始输出中提取目标应用的公开分支。
pub(crate) struct AppBranchesParser(Reader<Branches>);

impl AppBranchesParser {
    pub(crate) fn new(app_id: NonZeroU32) -> Self {
        Self(Reader::new(Branches {
            app_id: app_id.to_string().into_bytes(),
            seek: Seek::App,
            used: 0,
            entry: None,
            pending: Vec::new(),
            result: Vec::new(),
            overflow: false,
        }))
    }

    pub(crate) fn feed(&mut self, bytes: &[u8]) {
        if !self.0.visitor.overflow {
            self.0.feed(bytes);
        }
    }

    /// 分支子树是否超过上限；正式路径只通过 `finish` 得知，避免使用半截结果。
    #[cfg(test)]
    pub(crate) fn overflow(&self) -> bool {
        self.0.visitor.overflow
    }

    /// `public` 固定排首位，其余按名称升序。
    pub(crate) fn finish(self) -> Result<Vec<Branch>, Overflow> {
        let mut state = self.0.visitor;
        if state.overflow {
            return Err(Overflow);
        }
        state
            .result
            .sort_by(|a, b| rank(&a.name).cmp(&rank(&b.name)));
        Ok(state.result)
    }
}

fn rank(name: &str) -> (bool, &str) {
    (name != "public", name)
}

/// 安装清单 `appmanifest_<appId>.acf` 结构截断或损坏。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ManifestParseError;

impl fmt::Display for ManifestParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Steam 安装清单结构不完整或已损坏")
    }
}

/// 核对唯一的 `AppState.appid` 与请求一致，再读取 `UserConfig.BetaKey`。
/// 仅完整的目标清单可将缺省或空 `BetaKey` 解释为 `public`。
pub(crate) fn parse_manifest_beta_key(
    expected_app_id: &str,
    content: &str,
) -> Result<Option<String>, ManifestParseError> {
    let content = content.strip_prefix('\u{FEFF}').unwrap_or(content);
    let mut scan = Scan::Space;
    let mut buf = Vec::new();
    let mut escaped = false;
    let mut pending_key: Option<(Vec<u8>, bool)> = None;
    let mut beta_key: Option<Vec<u8>> = None;
    let mut depth: usize = 0;
    // 0：位于 AppState 外；1：位于 AppState 根块内；2：位于 AppState → UserConfig 内。
    let mut stage: u8 = 0;
    let mut app_state_closed = false;
    let mut app_id_seen = false;

    for &byte in content.as_bytes() {
        match scan {
            Scan::Space => match byte {
                b' ' | b'\t' | b'\r' | b'\n' => (),
                b'"' => {
                    buf.clear();
                    escaped = false;
                    scan = Scan::Quoted;
                }
                b'{' => {
                    let name = manifest_key(pending_key.take().ok_or(ManifestParseError)?)?;
                    if stage == 0 && depth == 0 && eq(&name, b"appstate") {
                        if app_state_closed {
                            return Err(ManifestParseError);
                        }
                        stage = 1;
                    } else if stage == 1 && depth == 1 && eq(&name, b"userconfig") {
                        stage = 2;
                    } else if (stage == 1 && depth == 1 && eq(&name, b"appid"))
                        || (stage == 2 && depth == 2 && eq(&name, b"betakey"))
                    {
                        return Err(ManifestParseError);
                    }
                    depth = depth.checked_add(1).ok_or(ManifestParseError)?;
                }
                b'}' => {
                    if depth == 0 || pending_key.is_some() {
                        return Err(ManifestParseError);
                    }
                    depth -= 1;
                    if stage == 1 && depth == 0 {
                        stage = 0;
                        app_state_closed = true;
                    } else if stage == 2 && depth == 1 {
                        stage = 1;
                    }
                }
                _ => return Err(ManifestParseError),
            },
            Scan::Quoted => match byte {
                b'"' => {
                    scan = Scan::Space;
                    let token = mem::take(&mut buf);
                    if let Some(key) = pending_key.take() {
                        let key = manifest_key(key)?;
                        if depth == 0 {
                            return Err(ManifestParseError);
                        }
                        if stage == 1 && depth == 1 {
                            if eq(&key, b"userconfig") {
                                return Err(ManifestParseError);
                            }
                            if eq(&key, b"appid") {
                                if app_id_seen || token != expected_app_id.as_bytes() {
                                    return Err(ManifestParseError);
                                }
                                app_id_seen = true;
                            }
                        }
                        if stage == 2 && depth == 2 && eq(&key, b"betakey") {
                            beta_key = Some(token);
                        }
                    } else {
                        pending_key = Some((token, escaped));
                    }
                }
                b'\\' => {
                    if stage == 1
                        && depth == 1
                        && pending_key
                            .as_ref()
                            .is_some_and(|(key, _)| eq(key, b"appid"))
                    {
                        return Err(ManifestParseError);
                    }
                    escaped = true;
                    scan = Scan::Backslash;
                }
                b'\0' => return Err(ManifestParseError),
                byte => buf.push(byte),
            },
            Scan::Backslash => {
                if byte == b'\0' {
                    return Err(ManifestParseError);
                }
                scan = Scan::Quoted;
                buf.push(match byte {
                    b'n' => b'\n',
                    b't' => b'\t',
                    b'r' => b'\r',
                    byte => byte,
                });
            }
        }
    }

    if scan != Scan::Space
        || depth != 0
        || pending_key.is_some()
        || !app_state_closed
        || !app_id_seen
    {
        return Err(ManifestParseError);
    }
    Ok(beta_key.and_then(|value| {
        let value = text(&value);
        let value = value.trim();
        (!value.is_empty()).then(|| value.to_owned())
    }))
}

fn manifest_key((key, escaped): (Vec<u8>, bool)) -> Result<Vec<u8>, ManifestParseError> {
    if escaped
        && (eq(&key, b"appstate")
            || eq(&key, b"appid")
            || eq(&key, b"userconfig")
            || eq(&key, b"betakey"))
    {
        return Err(ManifestParseError);
    }
    Ok(key)
}

fn eq(left: &[u8], right: &[u8]) -> bool {
    left.eq_ignore_ascii_case(right)
}

fn seconds(value: &[u8]) -> Option<u64> {
    std::str::from_utf8(value)
        .ok()
        .and_then(|text| text.trim().parse().ok())
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const APP: NonZeroU32 = NonZeroU32::new(896660).unwrap();

    fn branch(name: &str, build_id: &str, time: Option<u64>, license: bool) -> Branch {
        Branch {
            name: name.into(),
            build_id: build_id.into(),
            description: String::new(),
            time_updated: time,
            license_required: license,
        }
    }

    fn public(description: &str) -> Branch {
        Branch {
            description: description.into(),
            ..branch("public", "15063060", Some(1_725_514_950), false)
        }
    }

    fn parse(app_id: NonZeroU32, output: &[u8]) -> Result<Vec<Branch>, Overflow> {
        let mut parser = AppBranchesParser::new(app_id);
        parser.feed(output);
        parser.finish()
    }

    /// 形如 SteamCMD `app_info_print`：两次打印，第一次因冷缓存只返回空对象。
    fn output(info: &str) -> String {
        format!(
            "\x1b[32mLoading Steam API...OK\x1b[0m\r\nConnecting anonymously to Steam Public...OK\r\n\
             \x1b[0mWaiting for client config...OK\r\n\"896660\"\r\n{{}}\r\n{info}Unloading Steam API...OK\r\n"
        )
    }

    const INFO: &str = "\"896660\"\n\
        {\n\
        \t\"common\"\n\
        \t{\n\
        \t\t\"name\"\t\t\"Valheim Dedicated Server\"\n\
        \t\t\"branches\"\t\t\"not an object\"\n\
        \t\t\"depots\"\n\
        \t\t{\n\
        \t\t\t\"buildid\"\t\t\"0\"\n\
        \t\t}\n\
        \t}\n\
        \t\"depots\"\n\
        \t{\n\
        \t\t\"896661\"\n\
        \t\t{\n\
        \t\t\t\"manifests\"\n\
        \t\t\t{\n\
        \t\t\t\t\"public\"\n\
        \t\t\t\t{\n\
        \t\t\t\t\t\"buildid\"\t\t\t\"1\"\n\
        \t\t\t\t}\n\
        \t\t\t\t\"beta\"\n\
        \t\t\t\t{\n\
        \t\t\t\t\t\"buildid\"\t\t\t\"2\"\n\
        \t\t\t\t}\n\
        \t\t\t}\n\
        \t\t}\n\
        \t\t\"BRANCHES\"\n\
        \t\t{\n\
        \t\t\t\"beta\"\n\
        \t\t\t{\n\
        \t\t\t\t\"buildid\"\t\t\t\"15123456\"\n\
        \t\t\t\t\"description\"\t\t\"Public Test Branch\"\n\
        \t\t\t\t\"PWDRequired\"\t\t\t\"1\"\n\
        \t\t\t}\n\
        \t\t\t\"legacy\"\n\
        \t\t\t{\n\
        \t\t\t\t\"description\"\t\t\t\"No build id\"\n\
        \t\t\t}\n\
        \t\t\t\"default\"\n\
        \t\t\t{\n\
        \t\t\t\t\"buildid\"\t\t\t\"14063781\"\n\
        \t\t\t\t\"TimeUpdated\"\t\t\t\"1698734685\"\n\
        \t\t\t\t\"pwdrequired\"\t\t\t\"0\"\n\
        \t\t\t\t\"config\"\n\
        \t\t\t\t{\n\
        \t\t\t\t\t\"buildid\"\t\t\t\"nested values are not branch fields\"\n\
        \t\t\t\t}\n\
        \t\t\t}\n\
        \t\t\t\"experimental-1\"\n\
        \t\t\t{\n\
        \t\t\t\t\"BuildId\"\t\t\t\"15200000\"\n\
        \t\t\t\t\"timeupdated\"\t\t\t\"not a number\"\n\
        \t\t\t\t\"LCSRequired\"\t\t\t\"1\"\n\
        \t\t\t}\n\
        \t\t\t\"public\"\n\
        \t\t\t{\n\
        \t\t\t\t\"buildid\"\t\t\t\"15063060\"\n\
        \t\t\t\t\"description\"\t\t\t\"Use { and } plus \\\"quotes\\\" and \\\\ and FAILED (No Connection)\"\n\
        \t\t\t\t\"timeupdated\"\t\t\t\"1725514950\"\n\
        \t\t\t\t\"pwdrequired\"\t\t\t\"\"\n\
        \t\t\t\t\"lcsrequired\"\t\t\t\"0\"\n\
        \t\t\t}\n\
        \t\t}\n\
        \t}\n\
        }\n";

    #[test]
    fn extracts_sorted_public_branches_from_the_target_app_only() {
        let mut expected = vec![public(
            "Use { and } plus \"quotes\" and \\ and FAILED (No Connection)",
        )];
        expected.push(Branch {
            time_updated: Some(1_698_734_685),
            ..branch("default", "14063781", None, false)
        });
        expected.push(branch("experimental-1", "15200000", None, true));
        assert_eq!(parse(APP, INFO.as_bytes()), Ok(expected.clone()));
        assert_eq!(parse(APP, output(INFO).as_bytes()), Ok(expected));
        // 其他应用的同名块不属于目标应用。
        assert_eq!(
            parse(NonZeroU32::new(232250).unwrap(), INFO.as_bytes()),
            Ok(vec![])
        );
    }

    #[test]
    fn chunk_boundaries_do_not_change_structure_or_escape_handling() {
        let bytes = output(INFO).into_bytes();
        for size in [1, 2, 3, 7, 64, 1024, bytes.len()] {
            let mut parser = AppBranchesParser::new(APP);
            for chunk in bytes.chunks(size) {
                parser.feed(chunk);
                assert!(!parser.overflow());
            }
            let mut branches = parser.finish().unwrap();
            let first = branches.remove(0);
            assert_eq!(first.name, "public");
            assert_eq!(first.build_id, "15063060");
            assert_eq!(branches.len(), 2);
        }
    }

    #[test]
    fn keeps_the_last_complete_subtree_that_has_a_valid_branch() {
        let empty = "\"896660\"\n{\n}\n";
        let mut later = INFO.replace("15063060", "16000000");
        later.push_str(&INFO.replace("15063060", "17000000"));
        let first = parse(APP, later.as_bytes()).unwrap().remove(0).build_id;
        assert_eq!(first, "17000000");
        let stale = format!("{INFO}{empty}");
        assert_eq!(
            parse(APP, stale.as_bytes()).unwrap().remove(0).build_id,
            "15063060"
        );
        assert_eq!(parse(APP, empty.as_bytes()), Ok(vec![]));
        // 输出在子树中途结束：未闭合的子树不替换已确认的结果。
        let cut = format!("{INFO}{}", &later[INFO.len()..INFO.len() + 200]);
        assert_eq!(
            parse(APP, cut.as_bytes()).unwrap().remove(0).build_id,
            "15063060"
        );
    }

    #[test]
    fn unbalanced_quotes_and_braces_in_prefix_lines_do_not_hide_the_block() {
        let noisy = format!(
            "Loaded \"odd\r\n[  0%] Checking for available updates...\r{}\"896660\"\r\n{{}}\r\n{INFO}",
            "\r"
        );
        assert_eq!(
            parse(APP, noisy.as_bytes()).unwrap().remove(0).build_id,
            "15063060"
        );
        // 多出的右括号不会结束尚未开始的目标块，也不会让解析器卡住。
        let stray = format!("}}}}\n{INFO}");
        assert_eq!(parse(APP, stray.as_bytes()).unwrap().len(), 3);
    }

    #[test]
    fn terminal_wrapping_inside_the_block_never_changes_the_result() {
        // Windows 控制台按列宽折行，并可能在行首行尾附带光标定位与清行序列；
        // 折行点可以落在任何字节之间，包括引号字符串和转义序列内部。
        let expected = parse(APP, INFO.as_bytes()).unwrap();
        let block = INFO.find('{').unwrap() + 1..INFO.rfind('}').unwrap();
        for at in block.step_by(23) {
            let mut wrapped = format!("{}{}", &INFO[..at], "\r\n\x1b[K\x1b[12;1H");
            wrapped.push_str(&INFO[at..]);
            assert_eq!(
                parse(APP, wrapped.as_bytes()),
                Ok(expected.clone()),
                "wrap at {at}"
            );
        }
        let long = INFO.replace(
            "Public Test Branch",
            "Public Test Branch \\\"quoted\\\" with a very long description that a 160 column console wraps",
        );
        let offset = long.find("very long").unwrap();
        let wrapped = format!("{}\r\n\x1b[K{}", &long[..offset], &long[offset..]);
        // 需要密码的分支不会因为描述被折行而失去 pwdrequired。
        let branches = parse(APP, wrapped.as_bytes()).unwrap();
        assert_eq!(branches.len(), 3);
        assert!(branches.iter().all(|branch| branch.name != "beta"));
        assert!(
            parse(APP, long.as_bytes())
                .unwrap()
                .iter()
                .all(|branch| branch.name != "beta")
        );
    }

    #[test]
    fn serialized_branches_match_the_public_contract() {
        let branches = parse(APP, INFO.as_bytes()).unwrap();
        assert_eq!(
            serde_json::to_value(&branches).unwrap(),
            json!([
                {"name":"public","buildId":"15063060","description":"Use { and } plus \"quotes\" and \\ and FAILED (No Connection)","timeUpdated":1725514950,"licenseRequired":false},
                {"name":"default","buildId":"14063781","description":"","timeUpdated":1698734685,"licenseRequired":false},
                {"name":"experimental-1","buildId":"15200000","description":"","licenseRequired":true}
            ])
        );
    }

    /// 生成只含一个分支的文档；`description` 的长度决定 `branches` 子树的体积。
    fn bulky(description: usize) -> String {
        format!(
            "\"896660\"\n{{\n\t\"depots\"\n\t{{\n\t\t\"branches\"\n\t\t{{\n\t\t\t\"public\"\n\t\t\t{{\n\t\t\t\t\"buildid\"\t\t\t\"15063060\"\n\t\t\t\t\"description\"\t\t\t\"{}\"\n\t\t\t}}\n\t\t}}\n\t}}\n}}\n",
            "x".repeat(description)
        )
    }

    /// `branches` 子树（含首尾花括号）在文档中的字节范围。
    fn subtree(text: &str) -> std::ops::Range<usize> {
        let head = text.find("\t\t{\n").unwrap() + 2;
        let end = text.rfind("\n\t}\n}\n").unwrap();
        assert!(text[head..].starts_with("{\n\t\t\t\"public\""));
        assert!(text[end - 1..].starts_with("}\n\t}\n}\n"));
        head..end
    }

    #[test]
    fn oversized_subtree_reports_overflow_instead_of_a_partial_list() {
        let exact = SUBTREE_LIMIT - subtree(&bulky(0)).len();
        let within = bulky(exact);
        assert_eq!(subtree(&within).len(), SUBTREE_LIMIT);
        let mut expected = branch("public", "15063060", None, false);
        expected.description = "x".repeat(exact);
        assert_eq!(parse(APP, within.as_bytes()), Ok(vec![expected]));

        let over = bulky(exact + 1);
        let range = subtree(&over);
        assert_eq!(range.len(), SUBTREE_LIMIT + 1);
        let bytes = over.as_bytes();
        let mut parser = AppBranchesParser::new(APP);
        parser.feed(&bytes[..range.end - 1]);
        assert!(!parser.overflow());
        // 子树的最后一个字节是它自己的右括号，计入后才会越界。
        parser.feed(&bytes[range.end - 1..]);
        assert!(parser.overflow());
        assert_eq!(parser.finish(), Err(Overflow));

        // 超限后继续输入不会恢复成成功，哪怕后面跟着完整的子树。
        for tail in [String::new(), INFO.to_owned(), "x".repeat(1 << 20)] {
            let mut parser = AppBranchesParser::new(APP);
            let huge = bulky(SUBTREE_LIMIT * 3);
            parser.feed(huge.as_bytes());
            parser.feed(tail.as_bytes());
            assert!(parser.overflow());
            assert_eq!(parser.finish(), Err(Overflow));
        }
    }

    fn depots_block() -> &'static str {
        &INFO[INFO.find("\n\t\"depots\"\n").unwrap() + 1..INFO.rfind("\n}\n").unwrap() + 1]
    }

    #[test]
    fn content_outside_the_subtree_is_discarded_without_counting() {
        let huge = format!(
            "\"896660\"\n{{\n\t\"common\"\n\t{{\n\t\t\"description\"\t\t\"{}\"\n\t}}\n\t\"extra\"\n\t{{\n\t\t\"branches\"\n\t\t{{\n\t\t\t\"x\"\n\t\t\t{{\n\t\t\t\t\"buildid\"\t\t\t\"1\"\n\t\t\t}}\n\t\t}}\n\t}}\n{}\n}}\n",
            "y".repeat(1 << 20),
            depots_block().trim_end()
        );
        let mut parser = AppBranchesParser::new(APP);
        parser.feed(huge.as_bytes());
        assert!(!parser.overflow());
        let branches = parser.finish().unwrap();
        assert_eq!(branches.len(), 3);
        assert!(branches.iter().all(|branch| branch.name != "x"));
        // 子树内单个超长词元同样触发上限。
        let long = format!(
            "\"896660\"\n{{\n\t\"depots\"\n\t{{\n\t\t\"branches\"\n\t\t{{\n\t\t\t\"public\"\n\t\t\t{{\n\t\t\t\t\"buildid\"\t\t\t\"1\"\n\t\t\t\t\"description\"\t\t\t\"{}\"\n\t\t\t}}\n\t\t}}\n\t}}\n}}\n",
            "z".repeat(SUBTREE_LIMIT * 2)
        );
        let mut parser = AppBranchesParser::new(APP);
        parser.feed(long.as_bytes());
        assert!(parser.overflow());
        assert_eq!(parser.finish(), Err(Overflow));
    }

    #[test]
    fn ansi_sequences_inside_the_subtree_count_toward_the_raw_byte_limit() {
        let base = bulky(0);
        let base_subtree = subtree(&base).len();
        let insert_at = base.find("\"description\"").unwrap();
        let ansi = "\x1b[K"; // 3 字节控制序列，ANSI 过滤后不产生任何文本字节。
        let remaining = SUBTREE_LIMIT - base_subtree;
        let count = remaining / ansi.len();
        let pad = remaining % ansi.len();

        // 原始字节恰好等于 64 KiB 上限时仍正常解析，且 ANSI 序列被过滤。
        let mut at_limit = bulky(pad);
        let pos = at_limit.find("\"description\"").unwrap();
        at_limit.insert_str(pos, &ansi.repeat(count));
        assert_eq!(subtree(&at_limit).len(), SUBTREE_LIMIT);
        let mut expected = branch("public", "15063060", None, false);
        expected.description = "x".repeat(pad);
        assert_eq!(parse(APP, at_limit.as_bytes()), Ok(vec![expected]));

        // 再多一个 ANSI 序列即超过 64 KiB 原始字节上限，必须报错而不是绕过限制。
        let mut over_limit = bulky(0);
        over_limit.insert_str(insert_at, &ansi.repeat(count + 1));
        assert!(subtree(&over_limit).len() > SUBTREE_LIMIT);
        let mut parser = AppBranchesParser::new(APP);
        parser.feed(over_limit.as_bytes());
        assert!(parser.overflow());
        assert_eq!(parser.finish(), Err(Overflow));

        // 子树外部的大量 ANSI 序列不计入 branches 子树体积。
        let outside = format!("{}{}", ansi.repeat(SUBTREE_LIMIT), bulky(0));
        assert_eq!(
            parse(APP, outside.as_bytes()),
            Ok(vec![branch("public", "15063060", None, false)])
        );
    }

    const MANIFEST_APP_ID: &str = "896660";

    fn manifest(user_config: &str) -> String {
        format!(
            "\"AppState\"\r\n{{\r\n\t\"appid\"\t\t\"{MANIFEST_APP_ID}\"\r\n\t\"installdir\"\t\t\"Valheim Dedicated Server\"\r\n{user_config}\t\"MountedDepots\"\r\n\t{{\r\n\t\t\"896661\"\t\t\"123\"\r\n\t}}\r\n}}\r\n"
        )
    }

    #[test]
    fn manifest_requires_one_exact_app_id_in_the_app_state() {
        let valid = manifest("\"nested\" { \"appid\" \"896661\" }");
        assert_eq!(parse_manifest_beta_key(MANIFEST_APP_ID, &valid), Ok(None));
        assert_eq!(
            parse_manifest_beta_key("896661", &valid),
            Err(ManifestParseError)
        );
        for invalid in [
            r#""AppState" {}"#,
            r#""AppState" { "UserConfig" { "appid" "896660" } }"#,
            r#""AppState" { "appid" {} }"#,
            r#""AppState" { "appid" 896660 }"#,
            r#""AppState" { "appid" "0896660" }"#,
            r#""AppState" { "appid" " 896660 " }"#,
            r#""AppState" { "appid" "\896660" }"#,
            r#""AppState" { "appid" "896660" "AppID" "896660" }"#,
            r#""AppState" { "appid" "896660" } "AppState" {}"#,
        ] {
            assert_eq!(
                parse_manifest_beta_key(MANIFEST_APP_ID, invalid),
                Err(ManifestParseError),
                "{invalid:?}"
            );
        }
    }

    #[test]
    fn manifest_rejects_escaped_critical_keys() {
        for invalid in [
            r#""AppState" { "app\id" "896660" }"#,
            r#""App\State" { "appid" "896660" }"#,
            r#""AppState" { "appid" "896660" "User\Config" { "BetaKey" "beta" } }"#,
            r#""AppState" { "appid" "896660" "UserConfig" { "Beta\Key" "beta" } }"#,
            r#""AppState" { "APP\ID" "896660" }"#,
        ] {
            assert_eq!(
                parse_manifest_beta_key(MANIFEST_APP_ID, invalid),
                Err(ManifestParseError),
                "{invalid:?}"
            );
        }
    }

    #[test]
    fn manifest_allows_escapes_in_unrelated_keys_and_values() {
        let valid = r#""AppState" {
            "appid" "896660"
            "extra\\key" "quoted\"value"
            "installdir" "C:\\Games\\Valheim"
            "UserConfig" { "BetaKey" "public-test" }
        }"#;
        assert_eq!(
            parse_manifest_beta_key(MANIFEST_APP_ID, valid),
            Ok(Some("public-test".into()))
        );
    }

    #[test]
    fn manifest_beta_key_is_read_from_user_config_case_insensitively() {
        for (key, value, expected) in [
            ("betakey", "public", "public"),
            ("BetaKey", "beta", "beta"),
            ("BETAKEY", "previous-1.2_build", "previous-1.2_build"),
            ("betakey", " needs-trimming ", "needs-trimming"),
        ] {
            let content = manifest(&format!(
                "\t\"UserConfig\"\r\n\t{{\r\n\t\t\"{key}\"\t\t\"{value}\"\r\n\t}}\r\n"
            ));
            assert_eq!(
                parse_manifest_beta_key(MANIFEST_APP_ID, &content)
                    .unwrap()
                    .as_deref(),
                Some(expected),
                "{key}={value}"
            );
            // 后出现的 UserConfig 以最后一次为准，嵌套对象里的同名键不算。
            let twice = manifest(&format!(
                "\t\"UserConfig\"\r\n\t{{\r\n\t\t\"betakey\"\t\t\"{value}\"\r\n\t\t\"nested\"\r\n\t\t{{\r\n\t\t\t\"betakey\"\t\t\"wrong\"\r\n\t\t}}\r\n\t}}\r\n\t\"UserConfig\"\r\n\t{{\r\n\t\t\"BetaKey\"\t\t\"latest\"\r\n\t}}\r\n"
            ));
            assert_eq!(
                parse_manifest_beta_key(MANIFEST_APP_ID, &twice)
                    .unwrap()
                    .as_deref(),
                Some("latest")
            );
        }
    }

    #[test]
    fn manifest_without_a_usable_beta_key_is_public() {
        assert_eq!(
            parse_manifest_beta_key(MANIFEST_APP_ID, &manifest("")),
            Ok(None)
        );
        assert_eq!(
            parse_manifest_beta_key(
                MANIFEST_APP_ID,
                &manifest("\t\"UserConfig\"\r\n\t{\r\n\t\t\"betakey\"\t\t\"\"\r\n\t}\r\n")
            ),
            Ok(None)
        );
        assert_eq!(
            parse_manifest_beta_key(
                MANIFEST_APP_ID,
                &manifest("\t\"UserConfig\"\r\n\t{\r\n\t\t\"betakey\"\t\t\"  \"\r\n\t}\r\n")
            ),
            Ok(None)
        );
        // 只有 AppState → UserConfig 这一层里的 BetaKey 才算数。
        assert_eq!(
            parse_manifest_beta_key(MANIFEST_APP_ID, &manifest("\t\"betakey\"\t\t\"beta\"\r\n")),
            Ok(None)
        );
        assert_eq!(
            parse_manifest_beta_key(
                MANIFEST_APP_ID,
                &manifest(
                    "\t\"Other\"\r\n\t{\r\n\t\t\"UserConfig\"\r\n\t\t{\r\n\t\t\t\"betakey\"\t\t\"beta\"\r\n\t\t}\r\n\t}\r\n"
                )
            ),
            Ok(None)
        );
        // 带 UTF-8 BOM 和转义路径的合法清单也能正常解析。
        let with_escapes = format!(
            "\u{FEFF}{}",
            manifest("\t\"path\"\t\t\"C:\\\\Games\\\\\\\"Valheim\\\"\"\r\n")
        );
        assert_eq!(
            parse_manifest_beta_key(MANIFEST_APP_ID, &with_escapes),
            Ok(None)
        );
        // 完整空 UserConfig 对象同样视为 public。
        assert_eq!(
            parse_manifest_beta_key(
                MANIFEST_APP_ID,
                &manifest("\t\"UserConfig\"\r\n\t{\r\n\t}\r\n")
            ),
            Ok(None)
        );
        // 非目标层级中的同名字段不视为类型错误，不影响外层合法结果。
        assert_eq!(
            parse_manifest_beta_key(
                MANIFEST_APP_ID,
                &manifest(
                    "\t\"Other\"\r\n\t{\r\n\t\t\"UserConfig\"\t\t\"not-an-object\"\r\n\t}\r\n"
                )
            ),
            Ok(None)
        );
        assert_eq!(
            parse_manifest_beta_key(
                MANIFEST_APP_ID,
                &manifest(
                    "\t\"UserConfig\"\r\n\t{\r\n\t\t\"nested\"\r\n\t\t{\r\n\t\t\t\"BetaKey\"\r\n\t\t\t{\r\n\t\t\t\t\"x\"\t\t\"1\"\r\n\t\t\t}\r\n\t\t}\r\n\t}\r\n"
                )
            ),
            Ok(None)
        );
        assert_eq!(
            parse_manifest_beta_key(
                MANIFEST_APP_ID,
                &manifest(
                    "\t\"Other\"\r\n\t{\r\n\t\t\"UserConfig\"\t\t\"scalar\"\r\n\t}\r\n\t\"UserConfig\"\r\n\t{\r\n\t\t\"nested\"\r\n\t\t{\r\n\t\t\t\"BetaKey\"\r\n\t\t\t{\r\n\t\t\t}\r\n\t\t}\r\n\t\t\"BetaKey\"\t\t\"beta-2\"\r\n\t}\r\n"
                )
            ),
            Ok(Some("beta-2".into()))
        );
    }

    #[test]
    fn manifest_wrong_value_types_for_user_config_or_beta_key_fail_parsing() {
        for invalid in [
            // AppState 下 UserConfig 为字符串（空串、非空串、不同大小写）
            manifest("\t\"UserConfig\"\t\t\"\"\r\n"),
            manifest("\t\"UserConfig\"\t\t\"public\"\r\n"),
            manifest("\t\"userconfig\"\t\t\"beta\"\r\n"),
            manifest("\t\"USERCONFIG\"\t\t\"something\"\r\n"),
            // 即使同时存在合法 UserConfig 块，出现字符串类型的 UserConfig 也必须报错
            manifest(
                "\t\"UserConfig\"\r\n\t{\r\n\t\t\"BetaKey\"\t\t\"beta\"\r\n\t}\r\n\t\"UserConfig\"\t\t\"\"\r\n",
            ),
            manifest(
                "\t\"UserConfig\"\t\t\"bad\"\r\n\t\"UserConfig\"\r\n\t{\r\n\t\t\"BetaKey\"\t\t\"public\"\r\n\t}\r\n",
            ),
            // UserConfig 下 BetaKey 为对象（空对象、非空对象、不同大小写）
            manifest("\t\"UserConfig\"\r\n\t{\r\n\t\t\"BetaKey\"\r\n\t\t{\r\n\t\t}\r\n\t}\r\n"),
            manifest(
                "\t\"UserConfig\"\r\n\t{\r\n\t\t\"betakey\"\r\n\t\t{\r\n\t\t\t\"nested\"\t\t\"beta\"\r\n\t\t}\r\n\t}\r\n",
            ),
            manifest(
                "\t\"UserConfig\"\r\n\t{\r\n\t\t\"BETAKEY\"\r\n\t\t{\r\n\t\t\t\"value\"\t\t\"\"\r\n\t\t}\r\n\t}\r\n",
            ),
            // 即使同块内另有字符串 BetaKey，出现对象类型的 BetaKey 也必须报错
            manifest(
                "\t\"UserConfig\"\r\n\t{\r\n\t\t\"BetaKey\"\t\t\"beta\"\r\n\t\t\"BetaKey\"\r\n\t\t{\r\n\t\t}\r\n\t}\r\n",
            ),
            manifest(
                "\t\"UserConfig\"\r\n\t{\r\n\t\t\"BetaKey\"\r\n\t\t{\r\n\t\t\t\"k\"\t\t\"v\"\r\n\t\t}\r\n\t\t\"BetaKey\"\t\t\"public\"\r\n\t}\r\n",
            ),
        ] {
            assert_eq!(
                parse_manifest_beta_key(MANIFEST_APP_ID, &invalid),
                Err(ManifestParseError),
                "{invalid:?}"
            );
        }
    }

    #[test]
    fn corrupted_or_truncated_manifests_return_parse_error() {
        for broken in [
            // 截断引号（恰好断在 BetaKey 值中间）
            "\"AppState\" { \"UserConfig\" { \"BetaKey\" \"beta",
            // 截断转义符
            "\"AppState\" { \"UserConfig\" { \"BetaKey\" \"beta\\",
            // 截断花括号（未闭合 UserConfig 或 AppState）
            "\"AppState\"\r\n{\r\n\t\"UserConfig\"\r\n\t{\r\n\t\t\"BetaKey\"\t\t\"beta\"\r\n\t}\r\n",
            "\"AppState\"\r\n{\r\n\t\"appid\"\t\t\"896660\"\r\n",
            // 多余孤立右花括号
            "\"AppState\"\r\n{\r\n}\r\n}\r\n",
            "}\r\n\"AppState\"\r\n{\r\n}\r\n",
            // 缺少 AppState 根块
            "",
            "   \r\n\t",
            "\t\"UserConfig\"\r\n\t{\r\n\t\t\"betakey\"\t\t\"beta\"\r\n\t}\r\n",
            "\"Other\"\r\n{\r\n\t\"AppState\"\r\n\t{\r\n\t}\r\n}\r\n",
            // 孤立键、尾部未闭合引号、引号外脏数据或匿名块
            "\"AppState\"\r\n{\r\n\t\"UserConfig\"\r\n\t{\r\n\t\t\"BetaKey\"\r\n\t}\r\n}\r\n",
            "\"AppState\"\r\n{\r\n}\r\n\"dangling\"",
            "\"AppState\"\r\n{\r\n}\r\n\"unclosed",
            "\"AppState\"\r\n{\r\n\tcorrupt\r\n}\r\n",
            "{}",
            "\"AppState\"\r\n{\r\n\t\"name\"\t\t\"bad\0value\"\r\n}\r\n",
        ] {
            assert_eq!(
                parse_manifest_beta_key(MANIFEST_APP_ID, broken),
                Err(ManifestParseError),
                "{broken:?}"
            );
        }
    }
}
