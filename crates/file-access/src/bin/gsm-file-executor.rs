#[cfg(target_os = "linux")]
fn main() -> std::process::ExitCode {
    match gsm_file_access::executor_main() {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("文件执行器启动失败：{error}");
            std::process::ExitCode::FAILURE
        }
    }
}

#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("文件执行器仅支持 Linux");
    std::process::exit(1);
}
