use super::*;
use std::{sync::mpsc, thread, time::Instant};

#[test]
fn old_and_new_open_frames_are_distinct() -> io::Result<()> {
    #[derive(Deserialize)]
    struct Legacy {
        generation: String,
        request: Request,
    }
    let call = Call::Scoped(Scoped {
        generation: "test".into(),
        request: Request::BeginDirectory { path: "dir".into() },
        body_version: Some(BODY_VERSION),
    });
    let bytes = serde_json::to_vec(&call)?;
    let old: Legacy = serde_json::from_slice(&bytes)?;
    assert_eq!(old.generation, "test");
    assert!(matches!(old.request, Request::BeginDirectory { .. }));
    let old = serde_json::to_vec(&Call::scoped("test", old.request))?;
    assert!(matches!(
        serde_json::from_slice::<Call>(&old)?,
        Call::Scoped(Scoped {
            body_version: None,
            ..
        })
    ));
    assert!(matches!(
        serde_json::from_str::<Opened<()>>("null")?,
        Opened::Legacy(())
    ));
    assert!(matches!(
        serde_json::from_str::<Opened<()>>("[1,null]")?,
        Opened::Negotiated(BODY_VERSION, ())
    ));
    Ok(())
}

#[test]
fn invalid_or_short_bodies_fail_and_eof_is_explicit() -> io::Result<()> {
    for size in [0, CHUNK_SIZE + 1, usize::MAX] {
        assert!(receive_write(&mut io::empty(), size).is_err());
    }
    assert!(receive_write(&mut &b"a"[..], 2).is_err());
    for size in [0, 1, 3, CHUNK_SIZE + 1] {
        let mut bytes = Vec::new();
        send(&mut bytes, &Result::<_, Failure>::Ok(size))?;
        assert_eq!(
            receive_read(&mut &bytes[..], true, &mut [0; 2]).is_ok(),
            size == 0
        );
    }
    let mut bytes = Vec::new();
    send_reply(&mut bytes, false, Ok(Value::Bytes(vec![0])))?;
    assert!(receive_read(&mut &bytes[..], true, &mut [0; 2]).is_err());
    Ok(())
}

// 每次写和读各等一次回执；用零容量通道隔离序列化和交接，不计 socket、文件或落盘。
fn roundtrips(binary: bool, rounds: usize) -> io::Result<()> {
    let generation = "00000000-0000-0000-0000-000000000001";
    let payload: Vec<_> = (0u8..=255).cycle().take(CHUNK_SIZE).collect();
    let (tx, requests) = mpsc::sync_channel::<Vec<u8>>(0);
    let (responses, rx) = mpsc::sync_channel(0);
    let server = thread::spawn(move || -> io::Result<()> {
        for frame in requests {
            let mut input = &frame[..];
            let Call::Scoped(scope) = receive(&mut input)? else {
                panic!()
            };
            assert_eq!(scope.generation, generation);
            let mut output = Vec::new();
            match scope.request {
                Request::Read {
                    size: CHUNK_SIZE, ..
                } => send_reply(
                    &mut output,
                    binary,
                    Ok(Value::Bytes((0u8..=255).cycle().take(CHUNK_SIZE).collect())),
                )?,
                req => {
                    let req = match req {
                        Request::WriteBinary { size } if binary => receive_write(&mut input, size)?,
                        Request::Write { .. } if !binary => req,
                        _ => panic!(),
                    };
                    let Request::Write { data } = req else {
                        panic!()
                    };
                    assert_eq!(data.len(), CHUNK_SIZE);
                    send_reply(&mut output, binary, Ok(Value::Unit(())))?;
                }
            }
            assert!(input.is_empty());
            responses.send(output).unwrap();
        }
        Ok(())
    });
    let mut result = vec![0; CHUNK_SIZE];
    let start = Instant::now();
    for index in 0..rounds {
        let mut upload = Vec::new();
        write_chunk(&mut upload, generation, binary, &payload)?;
        let sent = upload.len();
        tx.send(upload).unwrap();
        receive::<Result<(), Failure>>(&mut &rx.recv().unwrap()[..])??;
        let mut read = Vec::new();
        send(
            &mut read,
            &Call::scoped(
                generation,
                Request::Read {
                    offset: 0,
                    size: CHUNK_SIZE,
                },
            ),
        )?;
        tx.send(read).unwrap();
        let bytes = rx.recv().unwrap();
        assert_eq!(
            receive_read(&mut &bytes[..], binary, &mut result)??,
            CHUNK_SIZE
        );
        assert_eq!(result, payload);
        if index == 0 {
            eprintln!("二进制={binary} 写请求={sent} 读响应={}", bytes.len());
        }
    }
    eprintln!(
        "{rounds} 组读写：{:?}，每组 {:?}",
        start.elapsed(),
        start.elapsed() / rounds as u32
    );
    drop(tx);
    server.join().unwrap()
}

#[test]
fn both_framings_round_trip_full_blocks() -> io::Result<()> {
    roundtrips(false, 2)?;
    roundtrips(true, 2)
}

/// B8：执行器的 QuotaExceeded（EDQUOT）与 FileTooLarge（EFBIG）必须按
/// 原始错误种类往返，不得在 wire 层被降级为 Other。
#[test]
fn quota_and_file_size_failures_round_trip() {
    use std::io::ErrorKind::*;
    for kind in [QuotaExceeded, FileTooLarge] {
        let failure = Failure::from(io::Error::from(kind));
        assert_eq!(failure.kind, format!("{kind:?}"));
        let restored = io::Error::from(failure);
        assert_eq!(restored.kind(), kind, "{kind:?}");
    }
}

/// Linux 上明确锁定 EDQUOT/EFBIG 的 std 解码映射；若上游改变行为立即暴露。
#[cfg(target_os = "linux")]
#[test]
fn raw_os_errors_map_to_quota_and_file_size() {
    assert_eq!(
        io::Error::from_raw_os_error(libc::EDQUOT).kind(),
        io::ErrorKind::QuotaExceeded
    );
    assert_eq!(
        io::Error::from_raw_os_error(libc::EFBIG).kind(),
        io::ErrorKind::FileTooLarge
    );
}

#[test]
#[ignore = "手工测量旧版 JSON 双向编码与交接"]
fn measure_json() -> io::Result<()> {
    roundtrips(false, 512)
}

#[test]
#[ignore = "手工测量二进制双向编码与交接"]
fn measure_binary() -> io::Result<()> {
    roundtrips(true, 8192)
}
