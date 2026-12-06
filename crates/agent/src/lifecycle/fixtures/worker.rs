use std::io::{self, Read, Write};
use std::time::Duration;

fn get_frame(reader: &mut impl Read) -> io::Result<Vec<u8>> {
    let mut header = [0; 4];
    reader.read_exact(&mut header)?;
    let mut bytes = vec![0; u32::from_be_bytes(header) as usize];
    reader.read_exact(&mut bytes)?;
    Ok(bytes)
}

fn main() -> io::Result<()> {
    let mut stdin = io::stdin().lock();
    let mut stdout = io::stdout().lock();
    assert_eq!(
        get_frame(&mut stdin)?,
        br#"{"type":"hello","ipcMajor":1,"taskProtocol":1,"streamProtocol":1}"#
    );
    let id = if cfg!(hang_stop) {
        "target"
    } else {
        "unrelated"
    };
    let ready = format!(
        r#"{{"type":"ready","ipcMajor":1,"pluginId":"{id}","version":"1.0.0","actions":[{{"name":"echo","inputSchema":{{}},"outputSchema":{{}}}}]}}"#
    );
    stdout.write_all(&(ready.len() as u32).to_be_bytes())?;
    stdout.write_all(ready.as_bytes())?;
    stdout.flush()?;
    assert_eq!(get_frame(&mut stdin)?, br#"{"type":"shutdown"}"#);
    if cfg!(hang_stop) {
        std::thread::sleep(Duration::from_secs(60));
    }
    Ok(())
}
