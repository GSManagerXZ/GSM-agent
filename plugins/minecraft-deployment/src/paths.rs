use crate::model::invalid;
use gsm_plugin_sdk::{CallCode, CallError};
use std::path::{Component, Path, PathBuf};

/// 只做绝对性与词法校验，不创建目录；用于只读查询。
pub(crate) fn normalize(path: &Path) -> Result<PathBuf, CallError> {
    if !path.is_absolute() {
        return Err(invalid("部署目录必须是绝对路径"));
    }
    let mut named = false;
    for component in path.components() {
        match component {
            Component::Prefix(_) | Component::RootDir => {}
            Component::Normal(_) => named = true,
            Component::CurDir => {}
            Component::ParentDir => return Err(invalid("部署目录不能包含 .. 片段")),
        }
    }
    if !named {
        return Err(invalid("部署目录不能是卷根"));
    }
    std::path::absolute(path).map_err(|_| invalid("部署目录无法解析为绝对路径"))
}

/// 创建并核验目标目录：绝对路径、非卷根、沿途没有重解析点、不与插件私有状态重叠。
pub(crate) fn prepare(requested: &Path, private: &Path) -> Result<PathBuf, CallError> {
    let target = normalize(requested)?;
    let private = normalize(private)?;
    if under(&target, &private) || under(&private, &target) {
        return Err(invalid("部署目录不能与节点插件私有状态目录重叠"));
    }
    reject_redirected(&target)?;
    std::fs::create_dir_all(&target).map_err(|cause| directory_error("创建", &target, cause))?;
    reject_redirected(&target)?;
    Ok(target)
}

pub(crate) fn reject_redirected(target: &Path) -> Result<(), CallError> {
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
        value.replace('\\', "/").to_lowercase()
    } else {
        value.to_string()
    }
}

fn under(path: &Path, root: &Path) -> bool {
    let path = folded(&path.to_string_lossy());
    let root = folded(&root.to_string_lossy());
    if root.is_empty() {
        return false;
    }
    let root = root.trim_end_matches('/');
    path == root || path.starts_with(&format!("{root}/"))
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
    fn prepare_creates_the_directory_and_rejects_private_overlap() {
        let temp = tempfile::tempdir().unwrap();
        let target = temp.path().join("server");
        assert!(prepare(&target, &temp.path().join("state")).is_ok());
        assert!(target.is_dir());
        assert!(prepare(&target, temp.path()).is_err());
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
