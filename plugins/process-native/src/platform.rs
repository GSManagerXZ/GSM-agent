use crate::model::Config;
use anyhow::{Context, Result, ensure};
use std::{
    io::Read,
    path::{Path, PathBuf},
};

#[cfg(target_os = "linux")]
mod linux;
#[cfg(windows)]
mod windows;
#[cfg(target_os = "linux")]
use linux as backend;
#[cfg(windows)]
use windows as backend;

pub use backend::{Process, spawn};

pub struct Spawned {
    pub process: Process,
    pub pid: u32,
    pub stdout: Box<dyn Read + Send>,
    pub stderr: Box<dyn Read + Send>,
}

#[derive(Clone, Copy)]
pub struct Exit {
    pub code: Option<i64>,
    pub signal: Option<i32>,
}

pub(crate) fn cwd(config: &Config, default_dir: &Path) -> Result<PathBuf> {
    let path = match &config.cwd {
        Some(cwd) => std::path::absolute(default_dir.join(cwd))?,
        None => default_dir.to_path_buf(),
    };
    ensure!(
        std::fs::metadata(&path)
            .with_context(|| format!("无法访问工作目录 {}", path.display()))?
            .is_dir(),
        "工作路径不是目录：{}",
        path.display()
    );
    Ok(path)
}

fn candidates(program: &Path, cwd: &Path) -> Vec<PathBuf> {
    let mut result = vec![cwd.join(program)];
    if program.file_name() == Some(program.as_os_str())
        && let Some(path) = std::env::var_os("PATH")
    {
        result.extend(
            std::env::split_paths(&path).map(|directory| cwd.join(directory).join(program)),
        );
    }
    result
}
