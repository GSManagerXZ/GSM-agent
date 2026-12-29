//! 目录克隆的跨平台类型与词法校验。平台驱动见 `linux`/`windows` 子模块。

use crate::{DirectoryProof, invalid};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::io;

/// 与暂存树清理保持一致的深度护栏；克隆不再沿用 tree.rs 的条目/字节预算。
pub const MAX_CLONE_DEPTH: usize = 128;
/// 单个相对路径或链接文本的字节上限。
pub const MAX_CLONE_PATH: usize = 4096;
const MAX_EXCLUDES: usize = 16;
/// 嵌套实例的受管库也必须排除；不把调用者的其它顶层排除项扩大到子目录。
pub(crate) fn excluded_backup(name: &str, excludes: &[String]) -> bool {
    const ROOT: &str = ".gsm-game-backups";
    name.eq_ignore_ascii_case(ROOT) && excludes.iter().any(|s| s == ROOT)
}
/// 符号链接链式展开的最大跳数；同时充当循环检测上限。
pub(crate) const MAX_LINK_HOPS: usize = 40;
/// Windows `SYMLINK_FLAG_RELATIVE`：只重建相对符号链接。
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
const SYMLINK_FLAG_RELATIVE: u32 = 0x1;

/// 克隆任务的执行阶段；与插件 `TaskProgress.phase` 的取值一一对应。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ClonePhase {
    Scanning,
    Copying,
    Committing,
}

/// 插件把本结构映射为 `gsm-plugin-sdk::TaskProgress`：phase 即阶段，
/// `copied_bytes`/`total_bytes` 对应字节进度字段。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CloneProgress {
    pub phase: ClonePhase,
    pub copied_entries: u64,
    pub total_entries: Option<u64>,
    pub copied_bytes: u64,
    pub total_bytes: Option<u64>,
}

/// 原子发布成功后的回执；发布前取消或失败都不会产生本结构。
/// `proof` 是发布前从暂存目录句柄读取的真实身份，供插件与目标绑定严格比对。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CloneReceipt {
    pub entries: u64,
    pub bytes: u64,
    pub excluded_top_level: Vec<String>,
    pub proof: DirectoryProof,
}

/// `advance` 的一步结果：继续返回进度，`Done` 表示已原子发布。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CloneStep {
    Continue(CloneProgress),
    Done(CloneReceipt),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum CloneKind {
    File,
    Directory,
    Link,
}

/// 扫描页中的一个条目；`identity` 供复制阶段核对目录未被替换。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CloneNode {
    pub name: String,
    pub kind: CloneKind,
    pub size: u64,
    pub mode: u32,
    pub link: Option<String>,
    pub identity: String,
}

/// 执行器返回的克隆事务信息；Linux wire 协议与 Windows 测试编解码共用。
#[cfg(any(target_os = "linux", all(windows, test)))]
#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct CloneBeginInfo {
    pub source: DirectoryProof,
    pub uid: u32,
    pub gid: u32,
}

/// 平台无关的克隆请求；`source`/`target` 为当前授权视图内的绝对路径。
#[derive(Clone, Copy, Debug)]
pub struct CloneRequest<'a> {
    pub source: &'a str,
    pub target: &'a str,
    pub generation: &'a str,
    pub expected_source: Option<&'a DirectoryProof>,
    pub exclude_top_level: &'a [String],
}

/// 校验并去重顶层排除名单；非法名称在提交前即被拒绝。
pub(crate) fn validated_excludes(names: &[String]) -> io::Result<Vec<String>> {
    if names.len() > MAX_EXCLUDES {
        return Err(invalid("顶层排除名单最多 16 项"));
    }
    let mut unique = std::collections::BTreeSet::new();
    for name in names {
        let bytes = name.as_bytes();
        if name.is_empty()
            || bytes.len() > 255
            || bytes.contains(&b'/')
            || bytes.contains(&b'\\')
            || bytes.contains(&0)
            || name == "."
            || name == ".."
        {
            return Err(invalid("顶层排除项必须是非空单段文件名"));
        }
        unique.insert(name.clone());
    }
    Ok(unique.into_iter().collect())
}

/// 词法校验相对符号链接：归一化 `.`/`..` 后必须停留在源目录内部。
/// 平台分隔符严格区分：Linux 仅按 `/` 分段（`\` 只是普通文件名字符）；
/// Windows 按 `/` 与 `\` 分段并拒绝盘符冒号。两类平台都拒绝绝对路径与空段。
pub(crate) fn normalize_link(parent: &str, link: &str, windows: bool) -> io::Result<()> {
    let invalid_message = |message: String| io::Error::new(io::ErrorKind::InvalidInput, message);
    if link.is_empty() || link.len() > MAX_CLONE_PATH || link.contains('\0') {
        return Err(invalid_message("符号链接目标为空或过长".into()));
    }
    if link.starts_with('/') || (windows && link.starts_with('\\')) {
        return Err(invalid_message(format!("符号链接目标是绝对路径：{link:?}")));
    }
    if windows && link.contains(':') {
        return Err(invalid_message(format!(
            "符号链接目标包含盘符或流分隔符：{link:?}"
        )));
    }
    let mut depth = parent.split('/').filter(|part| !part.is_empty()).count();
    for part in link_parts(link, windows) {
        match part {
            "." => continue,
            ".." => {
                depth = depth.checked_sub(1).ok_or_else(|| {
                    invalid_message(format!("符号链接目标逃逸出源目录：{link:?}"))
                })?;
            }
            "" => return Err(invalid_message(format!("符号链接目标包含空段：{link:?}"))),
            name => {
                if windows && name.contains(':') {
                    return Err(invalid_message(format!(
                        "符号链接目标包含盘符或流分隔符：{link:?}"
                    )));
                }
                depth += 1;
            }
        }
    }
    if parent.len() + link.len() > MAX_CLONE_PATH {
        return Err(invalid_message("符号链接解析路径超出长度限制".into()));
    }
    Ok(())
}

/// 按平台拆分链接目标的组件：Linux 只认 `/`；Windows 同时认 `/` 与 `\`。
fn link_parts<'a>(link: &'a str, windows: bool) -> Vec<&'a str> {
    if windows {
        link.split(['/', '\\']).collect()
    } else {
        link.split('/').collect()
    }
}

/// Windows NTFS 卷默认大小写不敏感：符号链接表键与路径段查找统一折叠为
/// 同一规范键，防止 `Loop -> loop` 这类混合大小写自引用绕过循环检测（B2）。
/// 折叠必须按 UTF-16 码元一对一映射（与 NTFS `RtlUpcaseUnicodeString` /
/// `LCMapStringEx` 的大写表等价）：每个码元只映射到单个大写码元，`ß`、
/// `ﬁ` 这类多字符展开在表里不存在，`SS` 与 `ß` 折叠后仍是两个不同的键。
/// Rust 的 `to_uppercase` 会把 `ß` 展开为 `SS`，两键合并会让 `BTreeMap`
/// 建表时后者覆盖前者，检查 `SS` 自环时错误展开到 `ß` 的目标并放行真实
/// 自环；`to_lowercase` 另带词尾 σ 特殊规则（`ΟΣ` 折叠为 `ος`，与目标
/// 文本 `οσ` 折叠出的 `οσ` 按字节不同），同样不能用。这里只接受单码元
/// 大写映射（保留 `ΟΣ`/`οσ`/`Ος` 折叠一致），多字符展开与代理对保持
/// 原样。Linux 保持字节精确匹配，大小写敏感语义不受影响。
pub(crate) fn lookup_key(key: &str, windows: bool) -> String {
    if !windows {
        return key.to_string();
    }
    let mut units = Vec::with_capacity(key.len());
    for c in key.chars() {
        let mut upper = c.to_uppercase();
        let first = upper.next();
        if let (Some(one), None) = (first, upper.next())
            && (one as u32) < 0x10000
        {
            units.push(one as u16);
        } else {
            // 多字符展开（`ß`→`SS`）或星层平面字符（代理对）：NTFS 码元
            // 表中无此映射，逐码元保持原样。
            let mut buffer = [0u16; 2];
            units.extend_from_slice(c.encode_utf16(&mut buffer));
        }
    }
    String::from_utf16(&units).unwrap_or_else(|_| key.to_string())
}

/// 扫描完成后对待发布符号链接表做完整链式展开：每条链接在虚拟源树内
/// 逐跳解析（经过目录链接的 `..` 回退也纳入检查），任何中间步骤或最终
/// 落点越出克隆根、跳数超限或成环都拒绝发布。
pub(crate) fn verify_link_chains(
    links: &BTreeMap<String, String>,
    windows: bool,
) -> io::Result<()> {
    let invalid_message = |message: String| io::Error::new(io::ErrorKind::InvalidInput, message);
    // Windows 按同一折叠规范建表；链式展开的候选路径段用同一键查找。
    let table: BTreeMap<String, String> = links
        .iter()
        .map(|(rel, link)| (lookup_key(rel, windows), link.clone()))
        .collect();
    for (rel, link) in links {
        let parent = rel.rsplit_once('/').map_or("", |(parent, _)| parent);
        normalize_link(parent, link, windows).map_err(|error| {
            invalid_message(format!(
                "源目录内符号链接 {rel}（目标 {link:?}）无法克隆：{error}"
            ))
        })?;
        let parent_parts: Vec<&str> = parent.split('/').filter(|part| !part.is_empty()).collect();
        let mut hops = 0usize;
        let mut stack = parent_parts;
        expand_chain(&mut stack, link, &table, windows, &mut hops).map_err(|error| {
            invalid_message(format!(
                "源目录内符号链接 {rel}（目标 {link:?}）链式展开越出克隆根或存在循环：{error}"
            ))
        })?;
    }
    Ok(())
}

/// 在虚拟源树内展开一条链接目标；`stack` 是当前已解析的目录组件栈，
/// 命中待发布链接表时递归展开并共享同一个栈（跳数受限，成环即失败）。
fn expand_chain<'a>(
    stack: &mut Vec<&'a str>,
    link: &'a str,
    links: &'a BTreeMap<String, String>,
    windows: bool,
    hops: &mut usize,
) -> io::Result<()> {
    let invalid_message = |message: String| io::Error::new(io::ErrorKind::InvalidInput, message);
    for part in link_parts(link, windows) {
        match part {
            "." => continue,
            ".." => {
                stack.pop().ok_or_else(|| {
                    invalid_message(format!("符号链接链展开逃逸出克隆根：{link:?}"))
                })?;
            }
            "" => return Err(invalid_message(format!("符号链接目标包含空段：{link:?}"))),
            name => {
                if windows && name.contains(':') {
                    return Err(invalid_message(format!(
                        "符号链接目标包含盘符或流分隔符：{link:?}"
                    )));
                }
                let candidate = stack
                    .iter()
                    .copied()
                    .chain(std::iter::once(name))
                    .collect::<Vec<_>>()
                    .join("/");
                if let Some(target) = links.get(&lookup_key(&candidate, windows)) {
                    *hops += 1;
                    if *hops > MAX_LINK_HOPS {
                        return Err(invalid_message(format!(
                            "符号链接链展开超过 {MAX_LINK_HOPS} 跳，判定为循环链接"
                        )));
                    }
                    expand_chain(stack, target, links, windows, hops)?;
                } else {
                    stack.push(name);
                }
            }
        }
    }
    Ok(())
}

/// 目标身份与源目录同卷号+文件 ID 即视为位于源树内部；覆盖 Windows
/// SUBST 卷根映射等父路径循环检测不到的别名场景。
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub(crate) fn reject_same_identity(source_id: &str, candidate: &str) -> io::Result<()> {
    if source_id == candidate {
        return Err(invalid("目标目录位于源目录内部，无法克隆"));
    }
    Ok(())
}

/// 解析 Windows `REPARSE_DATA_BUFFER` 的 `SymbolicLinkReparseBuffer` 部分
/// （从 `SubstituteNameOffset` 字段开始的原始字节）。布局：
/// `SubstituteNameOffset: u16 @0`、`SubstituteNameLength: u16 @2`、
/// `PrintNameOffset: u16 @4`、`PrintNameLength: u16 @6`、`Flags: u32 @8`、
/// `PathBuffer: [u16] @12..`。只接受相对符号链接，按 UTF-16LE 解码替代名称。
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub(crate) fn parse_symlink_reparse(data: &[u8]) -> io::Result<String> {
    const HEADER: usize = 12;
    let short = || io::Error::new(io::ErrorKind::InvalidData, "符号链接重解析数据不完整");
    if data.len() < HEADER {
        return Err(short());
    }
    let sub_offset = u16::from_le_bytes(data[0..2].try_into().expect("2 bytes")) as usize;
    let sub_len = u16::from_le_bytes(data[2..4].try_into().expect("2 bytes")) as usize;
    let flags = u32::from_le_bytes(data[8..12].try_into().expect("4 bytes"));
    if flags & SYMLINK_FLAG_RELATIVE == 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "仅支持相对符号链接",
        ));
    }
    if sub_len == 0 || sub_len % 2 != 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "符号链接目标长度无效",
        ));
    }
    // NIT 1：替代名称按 UTF-16LE 编码，偏移必须按 2 字节对齐。
    if sub_offset % 2 != 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "符号链接目标偏移未按 UTF-16 对齐",
        ));
    }
    let start = HEADER
        .checked_add(sub_offset)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "符号链接目标偏移无效"))?;
    let end = start
        .checked_add(sub_len)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "符号链接目标长度越界"))?;
    if end > data.len() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "符号链接目标超出重解析数据边界",
        ));
    }
    let text: Vec<u16> = data[start..end]
        .chunks_exact(2)
        .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
        .collect();
    String::from_utf16(&text)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "符号链接目标不是有效 Unicode"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn excludes_are_validated_and_deduplicated() {
        let names = vec![".gsm-mc-saves".into(), ".gsm-mc-saves".into()];
        assert_eq!(
            validated_excludes(&names).unwrap(),
            vec![".gsm-mc-saves".to_string()]
        );
        assert_eq!(validated_excludes(&[]).unwrap(), Vec::<String>::new());
        for bad in ["", ".", "..", "a/b", "a\\b", "a\0b", &"x".repeat(256)] {
            let names = vec![bad.to_string()];
            assert!(validated_excludes(&names).is_err(), "{bad:?}");
        }
        let oversize = (0..17).map(|i| format!("n{i}")).collect::<Vec<_>>();
        assert!(validated_excludes(&oversize).is_err());
    }

    #[test]
    fn links_must_stay_inside_the_source_tree() {
        assert!(normalize_link("", "bin/../lib/v1.so", false).is_ok());
        assert!(normalize_link("a", "..", false).is_ok());
        assert!(normalize_link("a", "../..", false).is_err());
        assert!(normalize_link("", "../outside", false).is_err());
        assert!(normalize_link("a", "/etc/passwd", false).is_err());
        assert!(normalize_link("a", "a//b", false).is_err());
        assert!(normalize_link("a", "x\0y", false).is_err());
        // Windows 同时拒绝反斜杠逃逸与盘符；POSIX 允许名字里的冒号。
        assert!(normalize_link("a", r"..\..\etc", true).is_err());
        assert!(normalize_link("a", "C:\\tmp", true).is_err());
        assert!(normalize_link("a", "b:c", true).is_err());
        assert!(normalize_link("a", "b:c", false).is_ok());
        // Linux 只按 `/` 分段：反斜杠是普通文件名字符，不拆段也不算逃逸。
        assert!(normalize_link("a", r"..\..\etc", false).is_ok());
        assert!(normalize_link("a", r"sub\file", false).is_ok());
        // Windows 把 `\` 当分隔符：单一段名里的反斜杠照常拒绝为空段/逃逸。
        assert!(normalize_link("a", r"b\c", true).is_ok());
        assert!(normalize_link("", r"\etc", true).is_err());
        assert!(normalize_link("", r"\etc", false).is_ok());
    }

    #[test]
    fn chained_symlink_escapes_and_loops_are_rejected() {
        let mut links = std::collections::BTreeMap::new();
        // jump -> . 且 out -> jump/../outside：单条词法都过，链式展开逃逸。
        links.insert("jump".into(), ".".into());
        links.insert("out".into(), "jump/../outside".into());
        assert!(verify_link_chains(&links, false).is_err());
        // 循环链接 a -> b -> a。
        let mut loop_links = std::collections::BTreeMap::new();
        loop_links.insert("a".into(), "b".into());
        loop_links.insert("b".into(), "a".into());
        assert!(verify_link_chains(&loop_links, false).is_err());
        // 嵌套目录下的目录链接回退：nested/up -> . 且 nested/out -> up/../.. 逃逸。
        let mut nested = std::collections::BTreeMap::new();
        nested.insert("nested/up".into(), ".".into());
        nested.insert("nested/out".into(), "up/../..".into());
        assert!(verify_link_chains(&nested, false).is_err());
        // 合法链：经目录链接进入真实子目录并回退，仍停留在克隆根内。
        let mut inside = std::collections::BTreeMap::new();
        inside.insert("d".into(), "real/sub".into());
        inside.insert("back".into(), "d/../file".into());
        assert!(verify_link_chains(&inside, false).is_ok());
        // Linux 反斜杠目标是一个普通名字，链式展开不会分段逃逸。
        let mut slash = std::collections::BTreeMap::new();
        slash.insert("weird".into(), r"..\..\etc".into());
        assert!(verify_link_chains(&slash, false).is_ok());
        assert!(verify_link_chains(&slash, true).is_err());
        // 自引用链接同样被跳数上限拦截。
        let mut self_loop = std::collections::BTreeMap::new();
        self_loop.insert("self".into(), "self".into());
        assert!(verify_link_chains(&self_loop, false).is_err());
    }

    /// B2：Windows NTFS 大小写不敏感，混合大小写的自引用与目录链接循环
    /// 必须被拒绝；Linux 字节精确匹配语义不受影响。
    #[test]
    fn windows_case_insensitive_symlink_loops_are_rejected() {
        // Loop -> loop：按字节查表时是两个不同名字，NTFS 上是同一对象。
        let mut mixed = std::collections::BTreeMap::new();
        mixed.insert("Loop".into(), "loop".into());
        assert!(verify_link_chains(&mixed, true).is_err());
        assert!(verify_link_chains(&mixed, false).is_ok());
        // Dir/Link -> ../dir/link：目录链接回退后按大小写不敏感命中自身。
        let mut nested = std::collections::BTreeMap::new();
        nested.insert("Dir/Link".into(), "../dir/link".into());
        assert!(verify_link_chains(&nested, true).is_err());
        assert!(verify_link_chains(&nested, false).is_ok());
        // 大小写不一致的多级链：A -> dir/LINK -> DIR\link（Windows 分段含 `\`）。
        let mut chain = std::collections::BTreeMap::new();
        chain.insert("A".into(), "dir/LINK".into());
        chain.insert("DIR/LINK".into(), r"..\a".into());
        assert!(verify_link_chains(&chain, true).is_err());
    }

    /// NTFS 词尾 σ 大小写折叠：Rust 小写折叠把词尾 `Σ` 映射为 `ς`，
    /// 名为 `ΟΣ` 的链接折叠成 `ος`，而目标文本 `οσ` 折叠成 `οσ`，按字节
    /// 查表漏掉自环并照常发布；NTFS 上两个名字是同一对象。大写键没有
    /// 词尾特殊规则，两个名字折叠到同一键后被跳数上限拦截。
    #[test]
    fn windows_word_final_sigma_self_loop_is_rejected() {
        let mut sigma = std::collections::BTreeMap::new();
        sigma.insert("ΟΣ".into(), "οσ".into());
        assert!(verify_link_chains(&sigma, true).is_err());
        // Linux 字节精确匹配：两个名字确实是不同对象，不构成循环。
        assert!(verify_link_chains(&sigma, false).is_ok());
    }

    /// B4：NTFS 码元大写表不做多字符展开，`SS` 与 `ß` 是两个不同名字、
    /// 折叠后仍是两个不同的键。旧实现用 `to_uppercase` 把两键合并，
    /// 建表时 `ß` 的条目覆盖 `SS` 的条目，检查 `SS` 自环时错误展开到
    /// `data` 并放行真实自环；单独 `ß -> SS`（普通文件）也会被误拒。
    #[test]
    fn windows_sharp_s_and_ss_stay_distinct_keys() {
        // `SS` 链接自环 + `ß` 指向普通文件 `data`：自环必须被拒，
        // 且不能把 `SS` 展开到 `ß` 的目标。
        let mut merged = std::collections::BTreeMap::new();
        merged.insert("SS".into(), "SS".into());
        merged.insert("ß".into(), "data".into());
        assert!(verify_link_chains(&merged, true).is_err());
        // Linux 字节精确：`SS -> SS` 本身就是自环，同样必须被拒。
        assert!(verify_link_chains(&merged, false).is_err());
        // 单独 `ß -> data`：两个平台都不构成循环，必须放行。
        let mut plain = std::collections::BTreeMap::new();
        plain.insert("ß".into(), "data".into());
        assert!(verify_link_chains(&plain, true).is_ok());
        assert!(verify_link_chains(&plain, false).is_ok());
        // 单独 `ß -> SS`：目标是普通文件 `SS`，NTFS 上两个名字不同，
        // 不构成循环，必须放行（旧行为把 `SS` 折叠进 `ß` 的键而误拒）。
        let mut sharp = std::collections::BTreeMap::new();
        sharp.insert("ß".into(), "SS".into());
        assert!(verify_link_chains(&sharp, true).is_ok());
        assert!(verify_link_chains(&sharp, false).is_ok());
        // 希腊文词尾 σ 仍是单码元折叠：`ΟΣ -> οσ` 与 `ΟΣ -> Ος` 都是
        // 同名自引用，必须被拒（与既有用例互补）。
        let mut sigma = std::collections::BTreeMap::new();
        sigma.insert("ΟΣ".into(), "οσ".into());
        assert!(verify_link_chains(&sigma, true).is_err());
        let mut final_sigma = std::collections::BTreeMap::new();
        final_sigma.insert("ΟΣ".into(), "Ος".into());
        assert!(verify_link_chains(&final_sigma, true).is_err());
    }

    #[test]
    fn same_identity_rejects_volume_root_aliases() {
        assert!(reject_same_identity("1:abc", "1:abc").is_err());
        assert!(reject_same_identity("1:abc", "2:abc").is_ok());
        assert!(reject_same_identity("1:abc", "1:abd").is_ok());
    }

    /// 构造 SymbolicLinkReparseBuffer 原始字节（从 SubstituteNameOffset 起）。
    fn reparse_buffer(sub: &[u16], flags: u32) -> Vec<u8> {
        let mut data = Vec::new();
        let sub_bytes: Vec<u8> = sub.iter().flat_map(|v| v.to_le_bytes()).collect();
        data.extend_from_slice(&0u16.to_le_bytes()); // SubstituteNameOffset
        data.extend_from_slice(&(sub_bytes.len() as u16).to_le_bytes()); // SubstituteNameLength
        data.extend_from_slice(&0u16.to_le_bytes()); // PrintNameOffset
        data.extend_from_slice(&0u16.to_le_bytes()); // PrintNameLength
        data.extend_from_slice(&flags.to_le_bytes()); // Flags
        data.extend_from_slice(&sub_bytes); // PathBuffer
        data
    }

    #[test]
    fn windows_symlink_reparse_buffers_parse_strictly() {
        // 相对文件符号链接与目录符号链接都按同一内存布局解析。
        for name in ["lib/v1.so", "nested/dir"] {
            let target: Vec<u16> = name.encode_utf16().collect();
            let buffer = reparse_buffer(&target, SYMLINK_FLAG_RELATIVE);
            assert_eq!(parse_symlink_reparse(&buffer).unwrap(), name);
        }
        // 带非零偏移的常规布局（PrintName 在前，SubstituteName 随后）。
        let target: Vec<u16> = "lib/v1.so".encode_utf16().collect();
        let print: Vec<u16> = "C:\\link".encode_utf16().collect();
        let mut data = Vec::new();
        let sub_bytes: Vec<u8> = target.iter().flat_map(|v| v.to_le_bytes()).collect();
        let print_bytes: Vec<u8> = print.iter().flat_map(|v| v.to_le_bytes()).collect();
        let sub_offset = (print_bytes.len() + 2) as u16; // 保留终止 NUL
        data.extend_from_slice(&sub_offset.to_le_bytes());
        data.extend_from_slice(&(sub_bytes.len() as u16).to_le_bytes());
        data.extend_from_slice(&0u16.to_le_bytes());
        data.extend_from_slice(&(print_bytes.len() as u16).to_le_bytes());
        data.extend_from_slice(&SYMLINK_FLAG_RELATIVE.to_le_bytes());
        data.extend_from_slice(&print_bytes);
        data.extend_from_slice(&[0, 0]);
        data.extend_from_slice(&sub_bytes);
        assert_eq!(parse_symlink_reparse(&data).unwrap(), "lib/v1.so");
        // 非相对符号链接直接拒绝。
        let absolute = reparse_buffer(&target, 0);
        assert!(parse_symlink_reparse(&absolute).is_err());
        // 奇数字节长度拒绝。
        let mut odd = reparse_buffer(&target, SYMLINK_FLAG_RELATIVE);
        odd[2..4].copy_from_slice(&3u16.to_le_bytes());
        assert!(parse_symlink_reparse(&odd).is_err());
        // 偏移或长度越界拒绝。
        let mut out_of_bounds = reparse_buffer(&target, SYMLINK_FLAG_RELATIVE);
        out_of_bounds[2..4].copy_from_slice(&u16::MAX.to_le_bytes());
        assert!(parse_symlink_reparse(&out_of_bounds).is_err());
        assert!(parse_symlink_reparse(&data[..8]).is_err());
        assert!(parse_symlink_reparse(&[]).is_err());
        // NIT 1：未按 UTF-16 对齐的奇数偏移拒绝（否则会解码错位的字节对）。
        let mut misaligned = Vec::new();
        misaligned.extend_from_slice(&1u16.to_le_bytes()); // SubstituteNameOffset = 1
        misaligned.extend_from_slice(&2u16.to_le_bytes()); // SubstituteNameLength = 2
        misaligned.extend_from_slice(&0u16.to_le_bytes()); // PrintNameOffset
        misaligned.extend_from_slice(&0u16.to_le_bytes()); // PrintNameLength
        misaligned.extend_from_slice(&SYMLINK_FLAG_RELATIVE.to_le_bytes());
        misaligned.extend_from_slice(&[0, 65, 0]); // PathBuffer
        assert!(parse_symlink_reparse(&misaligned).is_err());
    }
}
