use std::io::{self, Read, Write};
use std::time::Duration;

fn get_frame(reader: &mut impl Read) -> io::Result<Vec<u8>> {
    let mut header = [0; 4];
    reader.read_exact(&mut header)?;
    let mut bytes = vec![0; u32::from_be_bytes(header) as usize];
    reader.read_exact(&mut bytes)?;
    Ok(bytes)
}

fn write_frame(writer: &mut impl Write, frame: &str) -> io::Result<()> {
    writer.write_all(&(frame.len() as u32).to_be_bytes())?;
    writer.write_all(frame.as_bytes())?;
    writer.flush()
}

fn main() -> io::Result<()> {
    let mut stdin = io::stdin().lock();
    let mut stdout = io::stdout().lock();
    let hello = get_frame(&mut stdin)?;
    let legacy =
        br#"{"type":"hello","ipcMajor":1,"taskProtocol":1,"streamProtocol":1,"reloadProtocol":1"#;
    let extra = hello.strip_prefix(legacy).expect("legacy Hello fields");
    assert!(extra == b"}" || extra.starts_with(b","));
    let (id, live) = if cfg!(reload_config) {
        let config = std::path::PathBuf::from(std::env::var_os("GSM_PLUGIN_CONFIG_PATH").unwrap());
        if std::fs::read(&config)? != b"true" {
            return write_frame(
                &mut stdout,
                r#"{"type":"startupFailed","message":"test config rejected"}"#,
            );
        }
        let live = config.with_extension("live");
        std::fs::File::create_new(&live)?;
        ("configured", Some(live))
    } else if cfg!(hang_stop) {
        ("target", None)
    } else {
        ("unrelated", None)
    };
    let config_flag = if live.is_some() {
        ",\"hasConfig\":true"
    } else {
        ""
    };
    write_frame(
        &mut stdout,
        &format!(
            r#"{{"type":"ready","ipcMajor":1,"pluginId":"{id}","version":"1.0.0","actions":[{{"name":"echo","inputSchema":{{}},"outputSchema":{{}}}}]{config_flag}}}"#
        ),
    )?;
    assert_eq!(get_frame(&mut stdin)?, br#"{"type":"shutdown"}"#);
    if let Some(live) = live {
        std::thread::sleep(Duration::from_millis(150));
        std::fs::remove_file(live)?;
    }
    if cfg!(hang_stop) {
        std::thread::sleep(Duration::from_secs(60));
    }
    Ok(())
}
