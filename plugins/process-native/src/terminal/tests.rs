use super::*;
use std::{
    thread,
    time::{Duration, Instant},
};

fn fixture(interactive: bool) -> (Terminals, Arc<Session>, RunRef) {
    let target = reference(Uuid::new_v4(), Uuid::new_v4());
    let spec = CreateSpec {
        operation_key: Uuid::new_v4(),
        program: std::env::current_exe().unwrap().to_str().unwrap().into(),
        args: [
            "--exact",
            if interactive {
                "terminal::tests::interactive_child"
            } else {
                "terminal::tests::short_child"
            },
            "--ignored",
            "--nocapture",
        ]
        .map(str::to_owned)
        .into(),
        cwd: None,
        cols: DEFAULT_COLS,
        rows: DEFAULT_ROWS,
    };
    #[cfg(windows)]
    let session = Session::spawn_test_child(&spec, target.clone()).unwrap();
    #[cfg(unix)]
    let session = Session::spawn_bound(&spec, target.clone()).unwrap();
    let terminals = Terminals::default();
    terminals
        .0
        .lock()
        .unwrap()
        .insert(target.run_id, session.clone());
    (terminals, session, target)
}

#[test]
#[ignore = "由回归用例作为独立子进程调用"]
fn short_child() {
    println!("FINAL-ERROR-123");
    std::process::exit(17);
}

#[test]
#[ignore = "由回归用例作为独立子进程调用"]
fn interactive_child() {
    thread::spawn(|| {
        thread::sleep(Duration::from_secs(10));
        std::process::exit(18);
    });
    std::io::stdin().read_line(&mut String::new()).unwrap();
    for _ in 0..1024 {
        println!("0123456789-abcdefghijklmnopqrstuvwxyz");
    }
    short_child();
}

fn request(
    terminals: &Terminals,
    target: &RunRef,
    subscription_id: Uuid,
    call: Call,
) -> Result<Reply, Fault> {
    let value = terminals.dispatch(Operation {
        target: target.clone(),
        subscription_id,
        call,
    })?;
    Ok(serde_json::from_value(value).unwrap())
}

fn read_to_exit(terminals: &Terminals, target: &RunRef, sub: Uuid) -> u64 {
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut after_seq = 0;
    let mut output = Vec::new();
    loop {
        assert!(Instant::now() < deadline);
        let Reply::Output {
            chunks,
            exited,
            gap,
            next,
            ..
        } = request(terminals, target, sub, Call::Read { after_seq }).unwrap()
        else {
            panic!()
        };
        assert!(!gap);
        for chunk in chunks {
            assert_eq!(chunk.seq, after_seq + 1);
            after_seq = chunk.seq;
            output.extend(chunk.bytes);
        }
        if let Some(exit) = exited {
            assert_eq!(exit.code, Some(17));
            assert_eq!(next, after_seq + 1);
            assert_eq!(
                String::from_utf8_lossy(&output)
                    .matches("FINAL-ERROR-123")
                    .count(),
                1
            );
            return after_seq;
        }
        thread::yield_now();
    }
}

#[test]
fn first_subscription_after_exit_is_read_only_and_exact() {
    let (terminals, session, target) = fixture(false);
    let deadline = Instant::now() + Duration::from_secs(10);
    while session.is_live() {
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(2));
    }
    assert!(session.subscribe(Uuid::new_v4(), 0).is_err());
    let sub = Uuid::new_v4();
    for other in [
        reference(Uuid::new_v4(), target.run_id),
        RunRef {
            run_id: Uuid::new_v4(),
            ..target.clone()
        },
    ] {
        assert!(request(&terminals, &other, sub, Call::Subscribe { after_seq: 0 }).is_err());
    }
    let send = |call| request(&terminals, &target, sub, call);
    send(Call::Subscribe { after_seq: 0 }).unwrap();
    assert!(
        send(Call::Input {
            input_id: Uuid::new_v4(),
            bytes: vec![13]
        })
        .is_err()
    );
    assert!(matches!(
        send(Call::Resize { cols: 90, rows: 30 }),
        Ok(Reply::Size { applied: false, .. })
    ));
    let after_seq = read_to_exit(&terminals, &target, sub);
    send(Call::Detach).unwrap();
    assert!(send(Call::Read { after_seq }).is_err());
    send(Call::Subscribe { after_seq }).unwrap();
    assert!(matches!(
        send(Call::Read { after_seq }),
        Ok(Reply::Output { chunks, exited: Some(_), .. }) if chunks.is_empty()
    ));
}

#[test]
fn active_reader_sees_last_chunk_once_before_exit() {
    let (terminals, _session, target) = fixture(true);
    let sub = Uuid::new_v4();
    let send = |call| request(&terminals, &target, sub, call);
    send(Call::Subscribe { after_seq: 0 }).unwrap();
    assert!(matches!(
        send(Call::Resize { cols: 90, rows: 30 }),
        Ok(Reply::Size { applied: true, .. })
    ));
    assert!(matches!(
        send(Call::Read { after_seq: 0 }),
        Ok(Reply::Output { exited: None, .. })
    ));
    send(Call::Input {
        input_id: Uuid::new_v4(),
        bytes: vec![13],
    })
    .unwrap();
    assert!(read_to_exit(&terminals, &target, sub) > 1);
}
