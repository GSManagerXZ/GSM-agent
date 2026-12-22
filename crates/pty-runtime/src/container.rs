//! 容器 Runner 用管理有效身份持有 IPC；创建游戏的短命线程只能切到真实的游戏身份。
use anyhow::{Context, Result, ensure};

pub fn verify_runner() -> Result<()> {
    let game: u32 = std::env::var("GSM_GAME_UID")?.parse()?;
    if unsafe { libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) } != 0 {
        return Err(std::io::Error::last_os_error()).context("无法禁止容器 Runner 后续提权");
    }
    ensure!(
        unsafe {
            game != 0
                && libc::getuid() == game
                && libc::geteuid() != game
                && libc::geteuid() != 0
                && libc::getgroups(0, std::ptr::null_mut()) == 0
                && libc::prctl(libc::PR_GET_NO_NEW_PRIVS, 0, 0, 0, 0) == 1
        },
        "容器 Runner 未按管理与游戏双身份启动，拒绝以管理身份执行游戏"
    );
    Ok(())
}

pub fn spawn_as_game<T: Send>(spawn: impl FnOnce() -> Result<T> + Send) -> Result<T> {
    if std::env::var_os("GSM_GAME_UID").is_none() {
        return spawn();
    }
    verify_runner()?;
    std::thread::scope(|scope| {
        std::thread::Builder::new()
            .spawn_scoped(scope, || {
                // 不能用 libc 的进程级 setresuid，其他线程仍要维护节点私有状态和进程句柄。
                let uid = unsafe { libc::getuid() };
                if unsafe { libc::syscall(libc::SYS_setresuid, uid, uid, uid) } != 0 {
                    return Err(std::io::Error::last_os_error())
                        .context("切换游戏身份失败，未启动");
                }
                ensure!(unsafe { libc::geteuid() } == uid, "游戏身份未生效");
                spawn()
            })?
            .join()
            .map_err(|_| anyhow::anyhow!("游戏启动线程异常退出，请核对原运行代次"))?
    })
}
