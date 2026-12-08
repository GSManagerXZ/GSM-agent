use super::*;

#[test]
fn malformed_reply_closes_shared_connection_but_business_error_does_not() -> io::Result<()> {
    let (stream, mut server) = UnixStream::pair()?;
    let conn = Connection {
        stream: Arc::new(Mutex::new(Some(stream))),
        generation: "test".into(),
        root: None,
    };
    let shared = conn.clone();
    let worker = std::thread::spawn(move || -> io::Result<()> {
        let _: Call = receive(&mut server)?;
        send(
            &mut server,
            &Result::<(), _>::Err(Failure::from(io::Error::from(io::ErrorKind::NotFound))),
        )?;
        let _: Call = receive(&mut server)?;
        send(&mut server, &Result::<_, Failure>::Ok("wrong-reply-type"))?;
        Ok(())
    });
    assert_eq!(
        conn.call::<Vec<u8>>(Request::Read { offset: 0, size: 1 }, false)
            .unwrap_err()
            .kind(),
        io::ErrorKind::NotFound
    );
    assert_eq!(
        conn.call::<Vec<u8>>(Request::Read { offset: 1, size: 1 }, false)
            .unwrap_err()
            .kind(),
        io::ErrorKind::InvalidData
    );
    assert_eq!(
        shared
            .call::<Vec<u8>>(Request::Read { offset: 2, size: 1 }, false)
            .unwrap_err()
            .kind(),
        io::ErrorKind::NotConnected
    );
    worker.join().unwrap()
}
