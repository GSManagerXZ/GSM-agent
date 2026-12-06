use std::{
    io::{Cursor, Read, Seek, Write},
    process::{Command, Stdio},
};

fn u32_at(stream: &mut impl Read) -> usize {
    let mut bytes = [0; 4];
    stream.read_exact(&mut bytes).unwrap();
    u32::from_be_bytes(bytes) as usize
}

#[test]
fn unprivileged_decoder_returns_framed_bytes_and_exits() {
    let mut scratch = tempfile::tempfile().unwrap();
    let mut tar = tar::Builder::new(&mut scratch);
    let data = b"subprocess output";
    let mut header = tar::Header::new_gnu();
    header.set_size(data.len() as u64);
    header.set_mode(0o600);
    tar.append_data(&mut header, "folder/file", data.as_slice())
        .unwrap();
    tar.into_inner().unwrap().rewind().unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_gsm-plugin-file-manager"))
        .args(["--decode-archive", "tar", &std::process::id().to_string()])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::from(scratch))
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(&[1]).unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success(), "{}", output.status);
    let mut stream = Cursor::new(output.stdout);
    let size = u32_at(&mut stream);
    let mut metadata = vec![0; size];
    stream.read_exact(&mut metadata).unwrap();
    let entry: serde_json::Value = serde_json::from_slice(&metadata).unwrap();
    assert_eq!(entry["Entry"]["path"], "folder/file");
    let size = u32_at(&mut stream);
    let mut body = vec![0; size];
    stream.read_exact(&mut body).unwrap();
    assert_eq!(body, data);
    assert_eq!(u32_at(&mut stream), 0);
    assert_eq!(u32_at(&mut stream), 0);
    assert_eq!(stream.position() as usize, stream.get_ref().len());
}
