use super::*;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use uuid::Uuid;
use windows_sys::Win32::Foundation::{ERROR_ACCESS_DENIED, ERROR_FILE_NOT_FOUND, ERROR_PIPE_BUSY};

fn sample_name() -> String {
    format!("{PREFIX}gsm-terminal-pty-test-{}", Uuid::new_v4().simple())
}

fn os_code<T>(result: io::Result<T>) -> Option<u32> {
    result
        .err()
        .expect("expected an OS error")
        .raw_os_error()
        .map(|code| code as u32)
}

#[tokio::test]
async fn accepts_multiple_private_overlapped_connections() -> io::Result<()> {
    tokio::time::timeout(Duration::from_secs(5), async {
        let name = sample_name();
        let mut listener = Listener::bind(&name)?;
        let mut client1 = connect(&name).await?;
        let mut server1 = listener.accept().await?;
        let mut client2 = connect(&name).await?;
        let mut server2 = listener.accept().await?;

        client1.write_all(b"first").await?;
        client2.write_all(b"other").await?;
        let mut received = [0; 5];
        server2.read_exact(&mut received).await?;
        assert_eq!(&received, b"other");
        server1.read_exact(&mut received).await?;
        assert_eq!(&received, b"first");
        server1.write_all(b"reply").await?;
        client1.read_exact(&mut received).await?;
        assert_eq!(&received, b"reply");
        Ok(())
    })
    .await
    .expect("timed out waiting for named pipe IO")
}

#[tokio::test]
async fn rejects_duplicate_listener_and_preserves_busy_and_missing() -> io::Result<()> {
    let name = sample_name();
    assert_eq!(os_code(connect(&name).await), Some(ERROR_FILE_NOT_FOUND));
    assert!(endpoint_absent(&name)?);
    let listener = Listener::bind(&name)?;
    assert_eq!(os_code(Listener::bind(&name)), Some(ERROR_ACCESS_DENIED));
    let client = connect(&name).await?;
    assert_eq!(os_code(connect(&name).await), Some(ERROR_PIPE_BUSY));
    assert!(!endpoint_absent(&name)?);
    drop(client);
    drop(listener);
    assert_eq!(os_code(connect(&name).await), Some(ERROR_FILE_NOT_FOUND));
    Ok(())
}

#[tokio::test]
async fn rejects_remote_routes_before_any_redirector_use() {
    for name in [
        r"\\localhost\pipe\test",
        r"\\127.0.0.1\pipe\test",
        r"\\?\pipe\test",
    ] {
        assert_eq!(
            Listener::bind(name).err().unwrap().kind(),
            io::ErrorKind::InvalidInput
        );
        assert_eq!(
            connect(name).await.err().unwrap().kind(),
            io::ErrorKind::InvalidInput
        );
    }
}

#[test]
fn pipe_identity_uses_normalized_path_and_node_id() -> io::Result<()> {
    let dir = std::env::temp_dir().join(format!("GsmPtyPipe-{}", Uuid::new_v4().simple()));
    std::fs::create_dir(&dir)?;
    struct Cleanup(std::path::PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    let _cleanup = Cleanup(dir.clone());
    let child = dir.join("Child");
    std::fs::create_dir(&child)?;
    let id = "1234567890ABCDEF1234567890abcdef";
    let name = pipe_name(&dir, id)?;
    assert_eq!(
        name,
        pipe_name(&dir.join("child").join(".."), &id.to_ascii_lowercase())?
    );
    assert_eq!(pipe_name(&child, id)?, pipe_name(&dir.join("cHILD"), id)?);
    assert_ne!(name, pipe_name(&child, id)?);
    assert_ne!(name, pipe_name(&dir, "0234567890abcdef1234567890abcdef")?);
    Ok(())
}
