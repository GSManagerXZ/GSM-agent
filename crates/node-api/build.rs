use std::{env, error::Error, path::PathBuf};

fn main() -> Result<(), Box<dyn Error>> {
    let proto = PathBuf::from("../../proto");
    println!("cargo:rerun-if-changed={}", proto.display());
    let out = PathBuf::from(env::var_os("OUT_DIR").ok_or("missing OUT_DIR")?);
    let mut prost = prost_build::Config::new();
    prost.protoc_executable(protoc_bin_vendored::protoc_bin_path()?);
    prost.skip_source_info();
    tonic_prost_build::configure()
        .file_descriptor_set_path(out.join("gsm-agent-v1.bin"))
        .compile_with_config(
            prost,
            &[proto.join("gsm/agent/v1/agent.proto")],
            &[proto, protoc_bin_vendored::include_path()?],
        )?;
    Ok(())
}
