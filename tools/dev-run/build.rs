fn main() {
    println!(
        "cargo:rustc-env=GSM_DEV_TARGET={}",
        std::env::var("TARGET").expect("Cargo TARGET")
    );
}
