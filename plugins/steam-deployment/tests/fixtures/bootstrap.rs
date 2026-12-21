use std::{env, fs, path::Path};

fn main() {
    assert_eq!(env::args().last().unwrap(), "+quit");
    assert_eq!(
        env::current_dir().unwrap(),
        Path::new(&env::var_os("USERPROFILE").unwrap())
    );
    if !Path::new("steam.dll").exists() {
        assert!(!Path::new("steam.cfg").exists());
        fs::write("steam.dll", b"MZfixture").unwrap();
        std::process::exit(7);
    }
    assert!(
        fs::read_to_string("steam.cfg")
            .unwrap()
            .contains("BootStrapperInhibitAll=enable")
    );
    println!("Loading Steam API...OK");
    if !cfg!(broken) {
        println!("Unloading Steam API...OK");
    }
}
