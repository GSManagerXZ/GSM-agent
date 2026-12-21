use super::*;
use crate::{
    CHUNK_SIZE,
    linux::{root::Root, server},
};
use std::{fs, os::unix::fs::DirBuilderExt, thread, time::Instant};

fn pair() -> io::Result<(Connection, UnixStream)> {
    let (stream, server) = UnixStream::pair()?;
    options(&stream)?;
    options(&server)?;
    assert_eq!(peer_uid(&stream)?, unsafe { libc::geteuid() });
    Ok((
        Connection {
            stream: Arc::new(Mutex::new(Some(stream))),
            generation: "test".into(),
            root: None,
            binary: false,
        },
        server,
    ))
}

#[test]
fn old_executor_disconnection_does_not_enable_batch() -> io::Result<()> {
    for supported in [false, true] {
        let (conn, mut server) = pair()?;
        let worker = std::thread::spawn(move || -> io::Result<()> {
            assert!(matches!(
                receive(&mut server)?,
                Call::Scoped(Scoped {
                    request: Request::InstanceBatchVersion {},
                    ..
                })
            ));
            if supported {
                send(&mut server, &Result::<_, Failure>::Ok("1"))?;
            }
            Ok(())
        });
        assert_eq!(conn.version(Request::InstanceBatchVersion {})?, supported);
        worker.join().unwrap()?;
    }
    Ok(())
}

#[test]
fn clone_probe_degrades_when_old_executor_breaks_off() -> io::Result<()> {
    let (conn, mut server) = pair()?;
    let worker = std::thread::spawn(move || -> io::Result<()> {
        // 旧执行器无法解析新探针帧，等价于直接断开连接。
        let _: Call = receive(&mut server)?;
        drop(server);
        Ok(())
    });
    assert!(!conn.version(Request::CloneVersion {})?);
    worker.join().unwrap()
}

#[test]
fn save_publish_requires_its_own_executor_capability() -> io::Result<()> {
    let (conn, mut server) = pair()?;
    let worker = thread::spawn(move || -> io::Result<()> {
        let _: Call = receive(&mut server)?;
        send(&mut server, &Result::<_, Failure>::Ok("1"))?;
        assert!(matches!(
            receive(&mut server)?,
            Call::Scoped(Scoped {
                request: Request::IdentityPublishVersion {},
                ..
            })
        ));
        Ok(())
    });
    assert!(conn.version(Request::InstanceBatchVersion {})?);
    assert!(!conn.version(Request::IdentityPublishVersion {})?);
    worker.join().unwrap()?;
    let fixture = Fixture::new()?;
    let (conn, worker) = fixture.connect()?;
    assert!(conn.version(Request::IdentityPublishVersion {})?);
    drop(conn);
    worker.join().unwrap()
}

#[test]
fn malformed_reply_closes_shared_connection_but_business_error_does_not() -> io::Result<()> {
    let (conn, mut server) = pair()?;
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

// 真实 Unix 套接字对与临时目录。只运行会话逻辑，不启动监听或变更身份。
struct Fixture {
    temp: tempfile::TempDir,
    root: Arc<Root>,
    lock: Arc<Mutex<()>>,
}
impl Fixture {
    fn new() -> io::Result<Self> {
        let temp = tempfile::tempdir()?;
        fs::DirBuilder::new()
            .mode(0o700)
            .create(temp.path().join("stage"))?;
        let root = Root::new(fs::File::open(temp.path())?, "stage".into(), unsafe {
            libc::geteuid()
        })?;
        Ok(Self {
            temp,
            root: Arc::new(root),
            lock: Arc::new(Mutex::new(())),
        })
    }
    fn connect(&self) -> io::Result<(Connection, thread::JoinHandle<io::Result<()>>)> {
        let (conn, stream) = pair()?;
        let root = self.root.clone();
        let lock = self.lock.clone();
        let task = thread::spawn(move || {
            let uid = peer_uid(&stream)?;
            match server::session(stream, &root, "test", &lock, uid) {
                Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => Ok(()),
                other => other,
            }
        });
        Ok((conn, task))
    }
}

fn begin(path: &str) -> Request {
    Request::BeginWrite {
        path: path.into(),
        mode: WriteMode::CreateNew,
    }
}

#[test]
fn legacy_executor_replies_select_json_before_any_body() -> io::Result<()> {
    for read in [false, true] {
        let (mut conn, mut server) = pair()?;
        let worker = thread::spawn(move || -> io::Result<()> {
            #[derive(Deserialize)]
            struct Legacy {
                request: Request,
            }
            let start: Legacy = receive(&mut server)?;
            if read {
                assert!(matches!(start.request, Request::OpenRead { .. }));
                send(
                    &mut server,
                    &Result::<_, Failure>::Ok(Entry {
                        name: "x".into(),
                        kind: crate::EntryKind::File,
                        size: 3,
                        modified_ms: None,
                        identity: "id".into(),
                        revision: "r".into(),
                    }),
                )?;
                assert!(matches!(
                    receive::<Legacy>(&mut server)?.request,
                    Request::Read { .. }
                ));
                send(&mut server, &Result::<_, Failure>::Ok(b"abc"))
            } else {
                assert!(matches!(start.request, Request::BeginWrite { .. }));
                send(&mut server, &Result::<_, Failure>::Ok(()))?;
                assert!(
                    matches!(receive::<Legacy>(&mut server)?.request, Request::Write { data } if data == b"abc")
                );
                send(&mut server, &Result::<_, Failure>::Ok(()))
            }
        });
        if read {
            let metadata = conn.open(Request::OpenRead { path: "x".into() })?;
            assert!(!conn.binary);
            let mut payload = [0; 3];
            Reader {
                conn,
                metadata,
                pos: 0,
            }
            .read_exact(&mut payload)?;
            assert_eq!(&payload, b"abc");
        } else {
            conn.open::<()>(begin("x"))?;
            assert!(!conn.binary);
            Writer { conn, done: false }.write_all(b"abc")?;
        }
        worker.join().unwrap()?;
    }
    Ok(())
}

#[test]
fn legacy_and_binary_writers_compete_for_one_publication() -> io::Result<()> {
    let fixture = Fixture::new()?;
    let barrier = Arc::new(std::sync::Barrier::new(2));
    let start = |binary| -> io::Result<_> {
        let (mut conn, task) = fixture.connect()?;
        if binary {
            conn.open::<()>(begin("x"))?;
        } else {
            conn.call::<()>(begin("x"), false)?;
        }
        assert_eq!(conn.binary, binary);
        let wait = barrier.clone();
        Ok(thread::spawn(move || -> io::Result<_> {
            let mut writer = Writer { conn, done: false };
            let write = writer.write_all(&vec![u8::from(binary); CHUNK_SIZE + 1]);
            wait.wait();
            write?;
            let result = writer.commit();
            task.join().unwrap()?;
            Ok(result)
        }))
    };
    let a = start(false)?;
    let b = start(true)?;
    let a = a.join().unwrap()?;
    let b = b.join().unwrap()?;
    assert_ne!(a.is_ok(), b.is_ok());
    let expected = vec![u8::from(b.is_ok()); CHUNK_SIZE + 1];
    assert_eq!(fs::read(fixture.temp.path().join("x"))?, expected);
    for binary in [true, false] {
        let (mut conn, task) = fixture.connect()?;
        let req = Request::OpenRead { path: "x".into() };
        let metadata = if binary {
            conn.open(req)?
        } else {
            conn.call(req, false)?
        };
        assert_eq!(conn.binary, binary);
        let mut data = Vec::new();
        Reader {
            conn,
            metadata,
            pos: 0,
        }
        .read_to_end(&mut data)?;
        assert_eq!(data, expected);
        task.join().unwrap()?;
    }
    Ok(())
}

#[test]
fn binary_stage_disconnect_and_stale_authorization_do_not_publish() -> io::Result<()> {
    let fixture = Fixture::new()?;
    for stale in [false, true] {
        let (mut conn, task) = fixture.connect()?;
        conn.open::<()>(begin("x"))?;
        if stale {
            conn.generation = "changed".into();
            assert!(conn.call::<Entry>(Request::Commit, true).is_err());
        } else {
            let mut state = conn.stream.lock().unwrap();
            let stream = state.as_mut().unwrap();
            send(
                stream,
                &Call::scoped("test", Request::WriteBinary { size: 3 }),
            )?;
            stream.write_all(b"a")?;
        }
        drop(conn);
        task.join().unwrap()?;
        assert!(!fixture.temp.path().join("x").exists());
        assert_eq!(fs::read_dir(fixture.temp.path().join("stage"))?.count(), 0);
    }
    let (mut conn, task) = fixture.connect()?;
    conn.open::<()>(Request::BeginDirectory { path: "dir".into() })?;
    let dir = Directory { conn };
    let mut file = dir.begin_write("staged")?;
    assert!(file.conn.binary);
    file.write_all(b"content")?;
    file.commit()?;
    dir.commit()?;
    task.join().unwrap()?;
    assert_eq!(
        fs::read(fixture.temp.path().join("dir/staged"))?,
        b"content"
    );
    Ok(())
}

#[test]
fn scoped_body_checks_original_root_and_commit_deadline() -> io::Result<()> {
    let fixture = Fixture::new()?;
    let game = fixture.temp.path().join("game");
    let old = fixture.temp.path().join("old");
    fs::create_dir(&game)?;
    for replace in [false, true] {
        let (mut conn, task) = fixture.connect()?;
        conn.open::<()>(Request::Instance {
            root: "/game".into(),
            proof: fixture.root.directory_proof("/game")?,
            request: Box::new(begin("x")),
        })?;
        let mut writer = Writer { conn, done: false };
        writer.write_all(b"first")?;
        if replace {
            fs::rename(&game, &old)?;
            fs::create_dir(&game)?;
            assert!(writer.write_all(b"second").is_err());
            writer.abort()?;
        } else {
            assert!(writer.commit_before(0).is_err());
        }
        task.join().unwrap()?;
        assert!(!game.join("x").exists() && !old.join("x").exists());
    }
    Ok(())
}

#[test]
fn unexpected_body_version_or_downgrade_breaks_session() -> io::Result<()> {
    let (mut conn, mut server) = pair()?;
    let worker = thread::spawn(move || -> io::Result<()> {
        let _: Call = receive(&mut server)?;
        send(
            &mut server,
            &Result::<_, Failure>::Ok(Opened::Negotiated(2, ())),
        )?;
        assert_eq!(server.read(&mut [0])?, 0);
        Ok(())
    });
    assert!(conn.open::<()>(begin("x")).is_err());
    worker.join().unwrap()?;
    let fixture = Fixture::new()?;
    let (mut conn, task) = fixture.connect()?;
    conn.open::<()>(begin("x"))?;
    assert!(
        conn.call::<()>(Request::Write { data: vec![1] }, false)
            .is_err()
    );
    assert!(task.join().unwrap().is_err());
    assert!(!fixture.temp.path().join("x").exists());
    Ok(())
}

#[test]
fn lost_binary_ack_invalidates_shared_session_without_replay() -> io::Result<()> {
    let (mut conn, mut server) = pair()?;
    let worker = thread::spawn(move || -> io::Result<()> {
        let _: Call = receive(&mut server)?;
        send(
            &mut server,
            &Result::<_, Failure>::Ok(Opened::Negotiated(1, ())),
        )?;
        let _: Call = receive(&mut server)?;
        let Request::Write { data } = receive_write(&mut server, 3)? else {
            panic!()
        };
        assert_eq!(data, b"abc");
        server.shutdown(std::net::Shutdown::Write)?;
        assert_eq!(server.read(&mut [0])?, 0);
        Ok(())
    });
    conn.open::<()>(begin("x"))?;
    let shared = conn.clone();
    let mut writer = Writer { conn, done: false };
    assert!(writer.write_all(b"abc").is_err());
    assert_eq!(
        shared.call::<()>(Request::Abort, false).unwrap_err().kind(),
        io::ErrorKind::NotConnected
    );
    worker.join().unwrap()
}

#[test]
#[ignore = "仅在隔离 Linux 目录测量本地 Unix 套接字对和临时文件"]
fn measure_sessions() -> io::Result<()> {
    let fixture = Fixture::new()?;
    let payload: Vec<_> = (0u8..=255).cycle().take(CHUNK_SIZE).collect();
    for binary in [false, true] {
        let name = binary.to_string();
        let (mut conn, task) = fixture.connect()?;
        if binary {
            conn.open::<()>(begin(&name))?;
        } else {
            conn.call::<()>(begin(&name), false)?;
        }
        let mut writer = Writer { conn, done: false };
        let start = Instant::now();
        for _ in 0..256 {
            writer.write_all(&payload)?;
        }
        let write = start.elapsed();
        let start = Instant::now();
        writer.commit()?;
        let commit = start.elapsed();
        task.join().unwrap()?;
        let (mut conn, task) = fixture.connect()?;
        let req = Request::OpenRead { path: name };
        let metadata = if binary {
            conn.open(req)?
        } else {
            conn.call(req, false)?
        };
        let mut reader = Reader {
            conn,
            metadata,
            pos: 0,
        };
        let mut data = vec![0; CHUNK_SIZE];
        let start = Instant::now();
        for _ in 0..256 {
            reader.read_exact(&mut data)?;
            assert_eq!(data, payload);
        }
        eprintln!(
            "二进制={binary}，16 MiB 写 {write:?}，提交 {commit:?}，读 {:?}",
            start.elapsed()
        );
        drop(reader);
        task.join().unwrap()?;
    }
    for reuse in [false, true] {
        let start = Instant::now();
        for _ in 0..100 {
            let (conn, task) = fixture.connect()?;
            assert_eq!(conn.verified_generation()?, "test");
            let (conn, task) = if reuse {
                (conn, task)
            } else {
                drop(conn);
                task.join().unwrap()?;
                fixture.connect()?
            };
            assert!(conn.version(Request::InstanceVersion {})?);
            let (conn, task) = if reuse {
                (conn, task)
            } else {
                drop(conn);
                task.join().unwrap()?;
                fixture.connect()?
            };
            assert!(conn.version(Request::InstanceBatchVersion {})?);
            drop(conn);
            task.join().unwrap()?;
        }
        eprintln!(
            "复用={reuse}，100 组授权代次/实例/批量能力往返 {:?}",
            start.elapsed()
        );
    }
    Ok(())
}
