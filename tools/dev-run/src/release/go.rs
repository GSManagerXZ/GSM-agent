use anyhow::{Context, Result, bail, ensure};
use std::{
    collections::BTreeSet,
    fs::{self, File},
    io::{self, Write},
    path::{Path, PathBuf},
    process::Command,
};

pub(super) struct Build {
    module: PathBuf,
    os: String,
    arch: &'static str,
}

impl Build {
    pub(super) fn check(module: &Path, os: &str, arch: &str) -> Result<Self> {
        let arch = match (os, arch) {
            ("windows" | "linux", "x86_64") => "amd64",
            _ => bail!("不支持 Go 插件目标 {os}/{arch}"),
        };
        ensure!(
            module.join("go.mod").is_file(),
            "缺少 {}",
            module.join("go.mod").display()
        );
        let build = Self {
            module: module.to_owned(),
            os: os.to_owned(),
            arch,
        };
        // 让 Go 使用 go.mod 校验最低工具链版本；不隐式下载或切换工具链。
        output(
            &mut build.go().args(["list", "-mod=readonly", "-m"]),
            "校验 go.mod（请安装满足其要求的 Go）",
        )?;
        Ok(build)
    }

    fn go(&self) -> Command {
        let mut command = Command::new("go");
        command
            .current_dir(&self.module)
            .env_remove(super::SIGNING_KEY_ENV)
            .envs([
                ("GOOS", self.os.as_str()),
                ("GOARCH", self.arch),
                ("GOAMD64", "v1"),
                ("CGO_ENABLED", "0"),
                ("GOTOOLCHAIN", "local"),
                ("GOWORK", "off"),
                ("GOFLAGS", ""),
            ]);
        command
    }

    pub(super) fn compile(&self, binary: &Path, notices: &Path) -> Result<()> {
        let spec = "{{if not .DepOnly}}main\t{{.Name}}{{else}}{{with .Module}}{{if not .Main}}{{.Path}}@{{.Version}}\t{{.Dir}}{{end}}{{end}}{{end}}";
        let packages = output(
            self.go()
                .args(["list", "-mod=readonly", "-deps", "-f", spec, "."]),
            "读取 Go 入口与依赖",
        )?;
        ensure!(
            packages.lines().any(|line| line == "main\tmain"),
            "Go 插件模块必须提供 main 包"
        );
        let status = self
            .go()
            .args([
                "build",
                "-mod=readonly",
                "-trimpath",
                "-buildvcs=false",
                "-o",
            ])
            .arg(binary)
            .arg(".")
            .status()
            .context("无法执行 Go 构建")?;
        ensure!(
            status.success() && binary.is_file(),
            "Go 构建未产出可执行文件（{status}）"
        );
        let goroot = output(self.go().args(["env", "GOROOT"]), "读取 Go 工具链目录")?;
        let mut file = File::create(notices)?;
        append_notices(&mut file, "Go standard library", Path::new(goroot.trim()))?;
        for line in packages
            .lines()
            .filter(|line| !line.is_empty() && *line != "main\tmain")
            .collect::<BTreeSet<_>>()
        {
            let (label, dir) = line.split_once('\t').context("Go 依赖缺少模块目录")?;
            ensure!(!dir.is_empty(), "Go 依赖 {label} 缺少模块目录");
            append_notices(&mut file, label, Path::new(dir))?;
        }
        Ok(())
    }
}

fn output(command: &mut Command, action: &str) -> Result<String> {
    let result = command
        .output()
        .with_context(|| format!("{action}：无法运行 go，请确认 Go 已安装且位于 PATH"))?;
    ensure!(
        result.status.success(),
        "{action}失败：{}",
        String::from_utf8_lossy(&result.stderr).trim()
    );
    String::from_utf8(result.stdout).context("Go 命令输出不是 UTF-8")
}

fn append_notices(output: &mut File, label: &str, dir: &Path) -> Result<()> {
    let mut notices = BTreeSet::new();
    for entry in fs::read_dir(dir)
        .with_context(|| format!("无法读取 {label} 的许可证目录 {}", dir.display()))?
    {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().to_ascii_uppercase();
        if matches!(
            name.split(['.', '-', '_']).next(),
            Some("LICENSE" | "COPYING" | "NOTICE" | "PATENTS")
        ) && entry.file_type()?.is_file()
        {
            notices.insert(entry.path());
        }
    }
    ensure!(
        !notices.is_empty(),
        "Go 依赖 {label} 缺少可附带的许可证文件"
    );
    for path in notices {
        let name = path
            .file_name()
            .context("许可证缺少文件名")?
            .to_string_lossy();
        writeln!(output, "\n===== {label}: {name} =====\n")?;
        io::copy(&mut File::open(path)?, output)?;
    }
    writeln!(output)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_unsupported_target_before_needing_a_module_or_go() {
        let error = Build::check(Path::new("nonexistent-module"), "linux", "aarch64")
            .err()
            .unwrap();
        assert!(error.to_string().contains("linux/aarch64"));
    }
}
