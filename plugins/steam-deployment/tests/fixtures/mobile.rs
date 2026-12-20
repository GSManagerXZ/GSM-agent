// 仅在临时目录运行的合成输出程序，不连接 Steam 或读取凭据。
use std::{env, fs, io::IsTerminal, path::Path, process};

fn main() {
    assert!(std::io::stdout().is_terminal());
    let profile = env::current_dir().unwrap();
    assert!(
        profile
            .parent()
            .unwrap()
            .ends_with("steam-deployment-data/accounts")
    );
    assert_eq!(env::current_exe().unwrap(), profile.join("steamcmd.exe"));
    for (key, suffix) in [
        ("USERPROFILE", ""),
        ("APPDATA", "Roaming"),
        ("LOCALAPPDATA", "Local"),
    ] {
        assert_eq!(Path::new(&env::var_os(key).unwrap()), profile.join(suffix));
    }
    let args: Vec<_> = env::args().collect();
    let option = |name| {
        args.windows(2)
            .find(|pair| pair[0] == name)
            .map(|pair| &pair[1])
    };
    assert_eq!(Path::new(option("+force_install_dir").unwrap()), profile);
    let case = option("+login").unwrap().as_str();
    let pid = process::id().to_string();
    const TIMEOUT: &str = "Waiting for user info...FAILED. Timed out.\nOK";
    const MIXED: &str = "Waiting for client config...OK\nWaiting for user info...fixture-unknown\nOK\nUnloading Steam API...OK";
    if let Some(value) = option("+@NoPromptForPassword") {
        assert_eq!(value, "1");
        assert_ne!(fs::read_to_string("first.pid").unwrap(), pid);
        assert!(!Path::new("../../accounts.json").exists());
        match case {
            "complete" => println!("Waiting for user info...OK"),
            "challenge" => println!("Password:\nWaiting for user info...OK"),
            "partial" => println!("Logged in OK"),
            "empty" => (),
            "mixed" => println!("{MIXED}"),
            "nonzero" => {
                println!("Waiting for user info...OK");
                process::exit(8);
            }
            "timeout" => println!("Logged in OK\n{TIMEOUT}"),
            "cancel" => {
                println!("Loading Steam API...");
                std::thread::park_timeout(std::time::Duration::from_secs(10));
            }
            _ => panic!("不应启动复验"),
        }
    } else {
        assert_eq!(Path::new("old.cache").exists(), case == "existing");
        fs::write("first.pid", pid).unwrap();
        println!("Please confirm the login in your Steam Mobile app.");
        println!("{}", if case == "expired" { TIMEOUT } else { MIXED });
        if case == "failed" {
            process::exit(8);
        }
    }
}
