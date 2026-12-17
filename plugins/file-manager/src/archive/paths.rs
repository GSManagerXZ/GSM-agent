use crate::tree::{MAX_DEPTH, MAX_ITEMS, budget};
use gsm_plugin_sdk::CallError;
use std::collections::BTreeMap;

#[derive(Default)]
pub struct Paths(BTreeMap<String, Item>);
struct Item {
    spelling: String,
    directory: bool,
    explicit: bool,
}

pub fn normalize(path: &str, directory: bool) -> Result<String, CallError> {
    let bad = || CallError::invalid(format!("归档条目路径无法安全解压：{path:?}"));
    if path.len() > 4096 || path.contains(['\\', '\0']) {
        return Err(bad());
    }
    let mut path = path;
    while let Some(rest) = path.strip_prefix("./") {
        path = rest;
    }
    if directory && let Some(rest) = path.strip_suffix('/') {
        path = rest;
    }
    if path.is_empty() || path.len() > 4096 {
        return Err(bad());
    }
    for (i, part) in path.split('/').enumerate() {
        if i >= MAX_DEPTH || part.is_empty() || matches!(part, "." | "..") || part.len() > 255 {
            return Err(bad());
        }
        if part.as_bytes().get(1) == Some(&b':') && part.as_bytes()[0].is_ascii_alphabetic() {
            return Err(bad());
        }
        if cfg!(windows) && windows_alias(part) {
            return Err(bad());
        }
    }
    Ok(path.into())
}

pub(crate) fn windows_alias(part: &str) -> bool {
    if part.ends_with([' ', '.'])
        || part.contains([':', '<', '>', '|', '"', '?', '*'])
        || part.chars().any(|c| c < ' ')
    {
        return true;
    }
    let device = part
        .split('.')
        .next()
        .unwrap_or_default()
        .trim_end_matches(' ')
        .to_ascii_uppercase();
    matches!(
        device.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) || ["COM", "LPT"].into_iter().any(|prefix| {
        device.strip_prefix(prefix).is_some_and(|suffix| {
            matches!(
                suffix,
                "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
            )
        })
    })
}

impl Paths {
    pub fn add(&mut self, path: &str, directory: bool) -> Result<Vec<String>, CallError> {
        self.add_checked(path, directory, cfg!(windows))
    }
    pub(crate) fn add_portable(
        &mut self,
        path: &str,
        directory: bool,
    ) -> Result<Vec<String>, CallError> {
        self.add_checked(path, directory, true)
    }
    fn add_checked(
        &mut self,
        path: &str,
        directory: bool,
        fold: bool,
    ) -> Result<Vec<String>, CallError> {
        let checked = normalize(path, directory)?;
        let parts = checked.split('/').collect::<Vec<_>>();
        let mut parents = Vec::new();
        let mut prefix = String::new();
        for (idx, part) in parts.iter().enumerate() {
            if idx != 0 {
                prefix.push('/');
            }
            prefix.push_str(part);
            let explicit = idx + 1 == parts.len();
            let is_directory = !explicit || directory;
            let key = if fold {
                prefix.to_uppercase()
            } else {
                prefix.clone()
            };
            if let Some(node) = self.0.get_mut(&key) {
                if node.spelling != prefix
                    || !node.directory
                    || !is_directory
                    || (explicit && node.explicit)
                {
                    return Err(CallError::invalid(format!(
                        "归档条目重复或父目录冲突：{prefix:?}"
                    )));
                }
                node.explicit |= explicit;
            } else {
                if self.0.len() == MAX_ITEMS {
                    return Err(budget("解压文件或隐式目录数量超出预算"));
                }
                self.0.insert(
                    key,
                    Item {
                        spelling: prefix.clone(),
                        directory: is_directory,
                        explicit,
                    },
                );
                if is_directory {
                    parents.push(prefix.clone());
                }
            }
        }
        Ok(parents)
    }
    pub fn len(&self) -> usize {
        self.0.len()
    }
    pub fn top_level(&self) -> Vec<String> {
        self.0
            .values()
            .filter(|x| !x.spelling.contains('/'))
            .map(|x| x.spelling.clone())
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn paths_reject_escape_and_accept_relative_utf8() {
        for path in [
            "../x", "/x", "C:x", "C:/x", "\\\\a\\b", "a//b", "x/../z", "a\\b", "a\0z",
        ] {
            assert!(normalize(path, false).is_err(), "{path:?}");
        }
        assert_eq!(
            normalize("./地图/hello world", false).ok().as_deref(),
            Some("地图/hello world")
        );
        assert!(windows_alias("NUL.txt"));
        assert!(windows_alias("x. "));
        assert!(!windows_alias("notes.txt"));
    }

    #[test]
    fn parents_are_created_once_and_conflicts_are_rejected() {
        let mut paths = Paths::default();
        assert_eq!(paths.add("a/b", false).ok().unwrap(), vec!["a"]);
        assert!(paths.add("a", true).is_ok_and(|v| v.is_empty()));
        assert!(paths.add("a/c", false).is_ok());
        assert!(paths.add("a", true).is_err());
        assert!(paths.add("a/b", false).is_err());
        assert!(paths.add("a/b/c", false).is_err());
        assert_eq!(paths.top_level(), vec!["a"]);
    }
}
