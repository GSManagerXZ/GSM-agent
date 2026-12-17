use crate::model::invalid;
use gsm_plugin_sdk::{CallCode, CallError};
use std::path::{Component, Path, PathBuf};

/// 只做绝对性与词法校验，不创建目录；用于用户给出的目录。
/// 拒绝 `..`、`.` 片段与重复分隔符；结尾的单个分隔符照旧接受并原样保留：旧版 Linux 的
/// `std::path::absolute` 保留它，部署记录按原字符串散列落盘，去掉就查不到旧记录。
/// 返回值沿用输入写法（记录键与回执不变）；触碰文件系统的调用方用 [`unsuffixed`] 做链接检查。
pub(crate) fn normalize(path: &Path) -> Result<PathBuf, CallError> {
    let canonical = rebuilt(path)?;
    // `Path` 的比较会忽略 `.` 与重复分隔符，按字符串比较却不会：两者混用会让重叠检查被
    // `/srv/./node/...` 或 `//` 绕过。这里只放行结尾的单个分隔符，其余写法差别一律拒绝；
    // Windows 的分量把 `/` 与 `\` 都当分隔符，这两种写法仍视为等价。
    let bytes = path.as_os_str().as_encoded_bytes();
    let separator = |byte: u8| std::path::is_separator(byte as char);
    let single_trailing =
        bytes.len() > 1 && separator(bytes[bytes.len() - 1]) && !separator(bytes[bytes.len() - 2]);
    let core = if single_trailing {
        &bytes[..bytes.len() - 1]
    } else {
        bytes
    };
    let canonical = canonical.as_os_str().as_encoded_bytes();
    let same = if cfg!(windows) {
        String::from_utf8_lossy(canonical).replace('\\', "/")
            == String::from_utf8_lossy(core).replace('\\', "/")
    } else {
        canonical == core
    };
    if !same {
        return Err(invalid(
            "部署目录必须写成规范的绝对路径，不能含 . 片段或重复的分隔符",
        ));
    }
    Ok(path.to_path_buf())
}

/// 按分量重建、不带结尾分隔符的实际路径（根目录不变）。
/// 带尾斜杠的路径会让 Linux 解析最后一个符号链接，`symlink_metadata` 与 `O_NOFOLLOW` 都挡不住，
/// 所以链接检查与打开目录必须用它，而不是带尾斜杠的记录写法。
pub(crate) fn unsuffixed(path: &Path) -> PathBuf {
    path.components().collect()
}

/// 按分量重建绝对路径：拒绝相对路径、`..` 和卷根，`.` 与重复分隔符被分量解析吸收。
/// 用于 Agent 提供的私有状态目录，它的写法不受用户控制。
fn rebuilt(path: &Path) -> Result<PathBuf, CallError> {
    if !path.is_absolute() {
        return Err(invalid("部署目录必须是绝对路径"));
    }
    let mut named = false;
    let mut canonical = PathBuf::new();
    for component in path.components() {
        match component {
            prefix @ (Component::Prefix(_) | Component::RootDir) => {
                canonical.push(prefix.as_os_str())
            }
            Component::Normal(name) => {
                named = true;
                canonical.push(name);
            }
            Component::CurDir => return Err(invalid("部署目录不能包含 . 片段")),
            Component::ParentDir => return Err(invalid("部署目录不能包含 .. 片段")),
        }
    }
    if !named {
        return Err(invalid("部署目录不能是卷根"));
    }
    Ok(canonical)
}

/// 创建并核验目标目录：绝对路径、非卷根、沿途没有重解析点、不与插件私有状态重叠。
pub(crate) fn prepare(requested: &Path, private: &Path) -> Result<PathBuf, CallError> {
    let target = normalize(requested)?;
    let private = rebuilt(private)?;
    if overlaps_private(&target, &private) {
        return Err(invalid("部署目录不能与节点插件私有状态目录重叠"));
    }
    reject_redirected(&target)?;
    std::fs::create_dir_all(&target).map_err(|cause| directory_error("创建", &target, cause))?;
    reject_redirected(&target)?;
    Ok(target)
}

/// 目标是否位于私有状态目录之内，或把它包含进来；按路径段比较，不要求目录已存在。
pub(crate) fn overlaps_private(target: &Path, private: &Path) -> bool {
    under(target, private) || under(private, target)
}

/// 打开目录之后按真实路径复核：词法校验放行的目录不能位于私有状态目录内，也不能把它包含进来。
/// `Scope::capture` 解析已存在的部分，符号链接或绑定挂载造成的“字面在外、实际在内”在这里暴露。
pub(crate) fn overlaps_real(target: &gsm_steam_maintenance::Scope, private: &Path) -> bool {
    match gsm_steam_maintenance::Scope::capture(private) {
        Ok(private) => target.overlaps(&private),
        Err(_) => true,
    }
}

pub(crate) fn reject_redirected(target: &Path) -> Result<(), CallError> {
    // 按去尾斜杠的实际路径逐级检查：带尾斜杠时系统会直接解析末级符号链接。
    let target = unsuffixed(target);
    for ancestor in target.ancestors() {
        match std::fs::symlink_metadata(ancestor) {
            Ok(meta) => {
                if redirected(&meta) {
                    return Err(invalid(format!(
                        "部署目录路径经过重解析点或符号链接：{}",
                        ancestor.display()
                    )));
                }
                if ancestor == target && !meta.is_dir() {
                    return Err(invalid("部署目录不是普通目录"));
                }
            }
            Err(cause) if cause.kind() == std::io::ErrorKind::NotFound => continue,
            Err(cause) => return Err(directory_error("检查", ancestor, cause)),
        }
    }
    Ok(())
}

pub(crate) fn redirected(meta: &std::fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        meta.file_attributes() & 0x400 != 0
    }
    #[cfg(not(windows))]
    {
        meta.file_type().is_symlink()
    }
}

fn directory_error(step: &str, path: &Path, cause: std::io::Error) -> CallError {
    if cause.kind() == std::io::ErrorKind::PermissionDenied {
        return crate::model::error(
            CallCode::Unavailable,
            format!(
                "[MINECRAFT_DIRECTORY_DENIED] {step}部署目录 {} 时系统拒绝访问；请检查节点运行账户对该目录及上级目录的权限，或另选可写目录后重试",
                path.display()
            ),
        );
    }
    crate::model::error(
        CallCode::Unavailable,
        format!("{step}部署目录 {} 失败：{cause}", path.display()),
    )
}

fn folded(value: &str) -> String {
    if cfg!(windows) {
        value.to_lowercase()
    } else {
        value.to_string()
    }
}

fn folded_parts(path: &Path) -> Vec<String> {
    path.components()
        .map(|component| folded(&component.as_os_str().to_string_lossy()))
        .collect()
}

/// 按路径段比较：`.` 片段和重复分隔符不构成路径段，所以 `/srv/./node/x`、`//srv/node/x`
/// 与 `/srv/node/x` 得出同一结论；Windows 另忽略大小写。
fn under(path: &Path, root: &Path) -> bool {
    let root = folded_parts(root);
    !root.is_empty() && folded_parts(path).starts_with(&root)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relative_and_root_targets_are_rejected() {
        assert!(normalize(Path::new("mc")).is_err());
        assert!(normalize(Path::new("../mc")).is_err());
        assert!(normalize(Path::new("/")).is_err());
        #[cfg(windows)]
        assert!(normalize(Path::new(r"C:\")).is_err());
        let absolute = if cfg!(windows) {
            PathBuf::from(r"D:\servers\mc")
        } else {
            PathBuf::from("/srv/mc")
        };
        assert!(normalize(&absolute).is_ok());
        assert!(normalize(&absolute.join("world")).is_ok());
    }

    #[test]
    fn overlap_detection_is_component_wise() {
        let root = if cfg!(windows) {
            PathBuf::from(r"D:\gsm\state")
        } else {
            PathBuf::from("/var/lib/gsm/state")
        };
        assert!(under(&root.join("minecraft-deployment-data"), &root));
        assert!(under(&root, &root));
        assert!(!under(
            if cfg!(windows) {
                Path::new(r"D:\gsm\state2")
            } else {
                Path::new("/var/lib/gsm/state2")
            },
            &root
        ));
        assert!(!under(
            if cfg!(windows) {
                Path::new(r"D:\servers\mc")
            } else {
                Path::new("/srv/mc")
            },
            &root
        ));
    }

    #[test]
    fn normalize_rejects_non_canonical_spellings_that_path_comparison_ignores() {
        let base = if cfg!(windows) {
            r"D:\node\minecraft-deployment-data"
        } else {
            "/srv/node/minecraft-deployment-data"
        };
        let sep = std::path::MAIN_SEPARATOR;
        for (suffix, ok) in [
            (format!("{sep}x"), true),
            (format!("{sep}.{sep}x"), false),
            (format!("{sep}{sep}x"), false),
            (format!("{sep}x{sep}."), false),
            (format!("{sep}.{sep}.{sep}x"), false),
            (format!("{sep}x{sep}{sep}"), false),
            (format!("{sep}x{sep}.{sep}"), false),
        ] {
            let raw = format!("{base}{suffix}");
            assert_eq!(normalize(Path::new(&raw)).is_ok(), ok, "{raw:?}");
        }
        // 结尾的单个分隔符是旧版部署记录的落盘写法：继续接受并原样返回，记录键与回执拼写不变。
        let suffixed = format!("{base}{sep}x{sep}");
        let ok = |value: Result<_, CallError>| value.unwrap_or_else(|e| panic!("{}", e.message));
        let normalized = ok(normalize(Path::new(&suffixed)));
        assert_eq!(normalized.as_os_str(), Path::new(&suffixed).as_os_str());
        assert_eq!(
            ok(rebuilt(Path::new(&suffixed))),
            PathBuf::from(format!("{base}{sep}x"))
        );
        let plain = PathBuf::from(format!("{base}{sep}x"));
        assert_eq!(unsuffixed(Path::new(&suffixed)), plain);
        assert_eq!(unsuffixed(&plain), plain);
        let root = PathBuf::from(if cfg!(windows) { r"D:\" } else { "/" });
        assert_eq!(unsuffixed(&root), root);
        // `Path` 的比较看不到这些写法差别：只比较 Path 会把它们当成规范的私有状态目录路径。
        let plain = PathBuf::from(format!("{base}{sep}x"));
        assert_eq!(Path::new(&format!("{base}{sep}.{sep}x")), plain);
        assert_eq!(Path::new(&format!("{base}{sep}{sep}x")), plain);
        assert_eq!(Path::new(&format!("{base}{sep}x{sep}")), plain);
    }

    #[cfg(unix)]
    #[test]
    fn trailing_separator_keeps_old_record_keys_but_checks_links_on_the_real_path() {
        use gsm_plugin_sdk::CallCode;
        let ok = |value: Result<_, CallError>| value.unwrap_or_else(|e| panic!("{}", e.message));
        fn rejected<T>(value: Result<T, CallError>) -> bool {
            matches!(value, Err(e) if matches!(e.code, CallCode::InvalidArgument))
        }
        let temp = tempfile::tempdir().unwrap();
        let private = temp.path().join("state");
        std::fs::create_dir(&private).unwrap();
        let game = temp.path().join("game");
        let suffixed = PathBuf::from(format!("{}/", game.display()));
        // 旧版按带尾斜杠的原字符串保存并散列部署记录：现在仍按同一写法创建、返回与查证。
        let target = ok(prepare(&suffixed, &private));
        assert_eq!(target.as_os_str(), suffixed.as_os_str());
        assert!(game.is_dir());
        // 末级是符号链接时，带尾斜杠的写法会被系统直接解析成目标目录；链接检查必须按实际路径拒绝。
        let real = temp.path().join("real");
        std::fs::create_dir(&real).unwrap();
        let alias = temp.path().join("alias");
        std::os::unix::fs::symlink(&real, &alias).unwrap();
        let alias = PathBuf::from(format!("{}/", alias.display()));
        // 系统层面：带尾斜杠时 symlink_metadata 看到的是目录而不是链接。
        assert!(!redirected(&std::fs::symlink_metadata(&alias).unwrap()));
        assert!(rejected(reject_redirected(&alias)));
        assert!(rejected(prepare(&alias, &private)));
        assert!(!real.join("eula.txt").exists());
        // 中间某一级是链接同样拒绝，即使末级写法带尾斜杠。
        let nested_alias = temp.path().join("link/inner");
        std::os::unix::fs::symlink(&real, temp.path().join("link")).unwrap();
        assert!(reject_redirected(&nested_alias).is_err());
        assert!(reject_redirected(Path::new(&format!("{}/", nested_alias.display()))).is_err());
        // 不带尾斜杠的真实目录不受影响。
        assert!(reject_redirected(&game).is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn overlap_detection_sees_through_dot_segments_and_extra_separators() {
        let private = "/srv/node/minecraft-deployment-data";
        let private = Path::new(private);
        // 字符串前缀比较会被这些写法绕过；按路径段比较后一律视为位于私有状态目录内。
        for raw in [
            "/srv/node/minecraft-deployment-data/./x",
            "/srv/node/minecraft-deployment-data//x",
            "/srv/./node/./minecraft-deployment-data/x/",
            "//srv/node/minecraft-deployment-data/x",
            "/srv/node/minecraft-deployment-data/",
            "/srv/node/minecraft-deployment-data/x/.",
        ] {
            let target = Path::new(raw);
            assert!(under(target, private), "{raw}");
            assert!(overlaps_private(target, private), "{raw}");
        }
        assert!(under(private, Path::new("/srv/./node")));
        assert!(!under(
            Path::new("/srv/node/minecraft-deployment-data2/x"),
            private
        ));
        assert!(!under(
            Path::new("/srv/node/minecraft-deployment-dat"),
            private
        ));
    }

    #[cfg(unix)]
    #[test]
    fn opened_directories_are_compared_by_real_path() {
        use gsm_steam_maintenance::Scope;
        let temp = tempfile::tempdir().unwrap();
        let private = temp.path().join("state");
        let alias = temp.path().join("alias");
        let create = |target: &Path| {
            prepare(target, &temp.path().join("unused")).unwrap_or_else(|e| panic!("{}", e.message))
        };
        create(&private);
        std::os::unix::fs::symlink(&private, &alias).unwrap();
        let inside = Scope::capture(&alias.join("mods")).unwrap();
        assert!(!overlaps_private(&alias.join("mods"), &private));
        assert!(overlaps_real(&inside, &private));
        let outside = Scope::capture(temp.path()).unwrap();
        // 目标目录把私有状态目录包含进来同样算重叠。
        assert!(overlaps_real(&outside, &private));
        let sibling = Scope::capture(&create(&temp.path().join("sibling"))).unwrap();
        assert!(!overlaps_real(&sibling, &private));
    }

    #[test]
    fn prepare_creates_the_directory_and_rejects_private_overlap() {
        let temp = tempfile::tempdir().unwrap();
        let target = temp.path().join("server");
        assert!(prepare(&target, &temp.path().join("state")).is_ok());
        assert!(target.is_dir());
        assert!(prepare(&target, temp.path()).is_err());
        // 私有状态目录来自 Agent，写法不规范也只按分量归一，不影响对目标目录的判断。
        let dot = temp.path().join(".").join("state");
        assert!(prepare(&target, &dot).is_ok());
        assert!(prepare(&temp.path().join("state").join("inner"), &dot).is_err());
        let private = temp.path().join("state");
        assert!(prepare(&private.join("nested"), &private).is_err());
        assert!(!private.exists());
    }

    #[cfg(unix)]
    #[test]
    fn redirected_parent_is_rejected_before_creation() {
        let temp = tempfile::tempdir().unwrap();
        let alias = temp.path().join("alias");
        std::os::unix::fs::symlink(temp.path(), &alias).unwrap();
        assert!(prepare(&alias.join("nested"), &temp.path().join("state")).is_err());
        assert!(!temp.path().join("nested").exists());
    }
}
