use crate::model::{
    CreateSpec, ErrorCode, MAX_COLS, MAX_ROWS, PROTOCOL_VERSION, Request, RequestCache, Response,
    RunRef,
};
use crate::pty::Session;
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use uuid::Uuid;

const MAX_RETAINED_RUNS: usize = 32;

struct State {
    retired: bool,
    sessions: HashMap<RunRef, Arc<Session>>,
    operations: HashMap<Uuid, ([u8; 32], RunRef)>,
    pending_operations: HashMap<Uuid, [u8; 32]>,
    requests: RequestCache,
    active_creates: usize,
}

pub struct RunnerService {
    pub node_id: Uuid,
    pub owner_id: Uuid,
    state: Mutex<State>,
}

impl RunnerService {
    pub fn new(node_id: Uuid, owner_id: Uuid) -> Self {
        Self {
            node_id,
            owner_id,
            state: Mutex::new(State {
                retired: false,
                sessions: HashMap::new(),
                operations: HashMap::new(),
                pending_operations: HashMap::new(),
                requests: RequestCache::default(),
                active_creates: 0,
            }),
        }
    }

    pub fn is_retired(&self) -> bool {
        self.state
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .retired
    }

    pub fn stop_all(&self) -> anyhow::Result<()> {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
        let mut failures = Vec::new();
        let sessions = loop {
            let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
            state.retired = true;
            if state.active_creates == 0 {
                break state.sessions.values().cloned().collect::<Vec<_>>();
            }
            if std::time::Instant::now() >= deadline {
                failures.push("异常关闭 Runner 时仍有 PTY 会话创建未完成".into());
                break state.sessions.values().cloned().collect();
            }
            drop(state);
            std::thread::sleep(std::time::Duration::from_millis(10));
        };

        std::thread::scope(|scope| {
            let stops: Vec<_> = sessions
                .iter()
                .filter(|session| session.info().state == crate::model::RunState::Running)
                .map(|session| {
                    scope.spawn(move || {
                        let result = if std::env::var_os("GSM_GAME_UID").is_some() {
                            session.begin_graceful_stop(Some(b"\x03"))
                        } else {
                            session.stop()
                        };
                        result.err().map(|error| {
                            format!("停止会话 {} 失败：{error:#}", session.info().run.run_id)
                        })
                    })
                })
                .collect();
            for stop in stops {
                match stop.join() {
                    Ok(Some(error)) => failures.push(error),
                    Ok(None) => {}
                    Err(_) => failures.push("停止 PTY 会话的工作线程异常退出".into()),
                }
            }
        });

        while sessions.iter().any(|session| session.is_live()) {
            if std::time::Instant::now() >= deadline {
                failures.push("等待 PTY 会话输出排空超时".into());
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        anyhow::ensure!(
            failures.is_empty(),
            "异常关闭 Runner 时 PTY 会话未全部收尾：{}",
            failures.join("；")
        );
        Ok(())
    }

    pub fn active_runs(&self) -> Vec<RunRef> {
        let sessions: Vec<_> = self
            .state
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .sessions
            .iter()
            .map(|(run, session)| (run.clone(), Arc::clone(session)))
            .collect();
        sessions
            .into_iter()
            .filter_map(|(run, session)| session.is_live().then_some(run))
            .collect()
    }

    pub fn handle(&self, request: Request) -> Response {
        match request {
            Request::Hello {
                protocol,
                node_id,
                expected_owner_id,
            } => {
                if protocol != PROTOCOL_VERSION {
                    return error(
                        None,
                        ErrorCode::ProtocolMismatch,
                        "unsupported protocol version",
                    );
                }
                if node_id != self.node_id {
                    return error(
                        None,
                        ErrorCode::Unavailable,
                        "runner belongs to another node",
                    );
                }
                if expected_owner_id.is_some_and(|expected| expected != self.owner_id) {
                    return error(
                        None,
                        ErrorCode::Unavailable,
                        "runner owner identity changed",
                    );
                }
                Response::Hello {
                    protocol: PROTOCOL_VERSION,
                    node_id: self.node_id,
                    owner_id: self.owner_id,
                }
            }
            Request::Status => {
                let sessions: Vec<_> = self
                    .state
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .sessions
                    .values()
                    .cloned()
                    .collect();
                let runs = sessions
                    .into_iter()
                    .filter(|session| session.is_live())
                    .count();
                Response::Status {
                    protocol: PROTOCOL_VERSION,
                    node_id: self.node_id,
                    owner_id: self.owner_id,
                    runs,
                }
            }
            Request::Create { request_id, spec } => self.create(request_id, spec),
            Request::List { request_id } => {
                let sessions: Vec<_> = self
                    .state
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .sessions
                    .values()
                    .cloned()
                    .collect();
                Response::Listed {
                    request_id,
                    runs: sessions.into_iter().map(|session| session.info()).collect(),
                }
            }
            Request::Get { request_id, run } => match self.session(&run) {
                Some(session) => Response::Found {
                    request_id,
                    run: session.info(),
                },
                None => error(Some(request_id), ErrorCode::NotFound, "run was not found"),
            },
            Request::FindOperation {
                request_id,
                operation_key,
                spec_fingerprint,
            } => {
                let state = self.state.lock().unwrap_or_else(|error| error.into_inner());
                match state.operations.get(&operation_key) {
                    Some((fingerprint, run))
                        if hex::encode(fingerprint) == spec_fingerprint.to_ascii_lowercase() =>
                    {
                        match state.sessions.get(run) {
                            Some(session) => Response::OperationFound {
                                request_id,
                                owner_id: self.owner_id,
                                run: session.info(),
                            },
                            None => error(
                                Some(request_id),
                                ErrorCode::Unavailable,
                                "operation result is no longer retained",
                            ),
                        }
                    }
                    Some(_) => error(
                        Some(request_id),
                        ErrorCode::Conflict,
                        "operation key fingerprint does not match",
                    ),
                    None => match state.pending_operations.get(&operation_key) {
                        Some(fingerprint)
                            if hex::encode(fingerprint)
                                == spec_fingerprint.to_ascii_lowercase() =>
                        {
                            Response::OperationPending {
                                request_id,
                                owner_id: self.owner_id,
                            }
                        }
                        Some(_) => error(
                            Some(request_id),
                            ErrorCode::Conflict,
                            "operation key fingerprint does not match",
                        ),
                        None => Response::OperationNotFound {
                            request_id,
                            owner_id: self.owner_id,
                        },
                    },
                }
            }
            Request::Subscribe {
                request_id,
                run,
                subscription_id,
                after_seq,
            } => match self.session(&run) {
                Some(session) => match session.subscribe(subscription_id, after_seq) {
                    Ok((first_available_seq, next_seq, gap)) => Response::Subscribed {
                        request_id,
                        subscription_id,
                        run,
                        first_available_seq,
                        next_seq,
                        gap,
                    },
                    Err(failure) => error(
                        Some(request_id),
                        ErrorCode::Unavailable,
                        &failure.to_string(),
                    ),
                },
                None => error(Some(request_id), ErrorCode::NotFound, "run was not found"),
            },
            Request::KeepAlive {
                request_id,
                run,
                subscription_id,
            } => match self.session(&run) {
                Some(session) => match session.keep_alive(subscription_id) {
                    Ok(()) => Response::Ok { request_id },
                    Err(failure) => {
                        error(Some(request_id), ErrorCode::NotFound, &failure.to_string())
                    }
                },
                None => error(Some(request_id), ErrorCode::NotFound, "run was not found"),
            },
            Request::Detach {
                request_id,
                run,
                subscription_id,
            } => match self.session(&run) {
                Some(session) => match session.detach(subscription_id) {
                    Ok(()) => Response::Ok { request_id },
                    Err(failure) => {
                        error(Some(request_id), ErrorCode::NotFound, &failure.to_string())
                    }
                },
                None => error(Some(request_id), ErrorCode::NotFound, "run was not found"),
            },
            Request::Attach {
                request_id,
                run,
                subscription_id,
                after_seq,
                max_bytes,
            } => {
                if max_bytes == 0 || max_bytes > 64 * 1024 {
                    return error(
                        Some(request_id),
                        ErrorCode::InvalidArgument,
                        "max_bytes must be between 1 and 65536",
                    );
                }
                match self.session(&run) {
                    Some(session) if session.has_subscription(subscription_id) => {
                        if session.output_drain_unavailable() && !session.output_drained() {
                            return error(
                                Some(request_id),
                                ErrorCode::Unavailable,
                                "PTY 输出无法确认完整排空；终态与尾输出尚未发送",
                            );
                        }
                        let (first_available_seq, next_seq, gap, chunks) =
                            session.output_after(after_seq, max_bytes);
                        let exited = session
                            .output_drained()
                            .then(|| session.info().exit)
                            .flatten();
                        Response::Output {
                            request_id,
                            run,
                            first_available_seq,
                            next_seq,
                            gap,
                            chunks,
                            exited,
                        }
                    }
                    Some(_) => error(
                        Some(request_id),
                        ErrorCode::NotFound,
                        "subscription is missing or expired",
                    ),
                    None => error(Some(request_id), ErrorCode::NotFound, "run was not found"),
                }
            }
            Request::Input {
                request_id,
                run,
                subscription_id,
                input_id,
                bytes,
            } => match self.session(&run) {
                Some(session) => match session.write_input(subscription_id, input_id, &bytes) {
                    Ok(accepted_bytes) => Response::InputAccepted {
                        request_id,
                        input_id,
                        accepted_bytes,
                    },
                    Err(failure) => error(
                        Some(request_id),
                        ErrorCode::Unavailable,
                        &failure.to_string(),
                    ),
                },
                None => error(Some(request_id), ErrorCode::NotFound, "run was not found"),
            },
            Request::Resize {
                request_id,
                run,
                subscription_id,
                cols,
                rows,
            } => {
                if cols == 0 || cols > MAX_COLS || rows == 0 || rows > MAX_ROWS {
                    return error(
                        Some(request_id),
                        ErrorCode::InvalidArgument,
                        "terminal dimensions are out of range",
                    );
                }
                match self.session(&run) {
                    Some(session) => {
                        match session.resize_for_subscription(subscription_id, cols, rows) {
                            Ok((cols, rows)) => Response::Resized {
                                request_id,
                                applied: true,
                                cols,
                                rows,
                                error: None,
                            },
                            Err(failure) => {
                                let actual = session.info();
                                Response::Resized {
                                    request_id,
                                    applied: false,
                                    cols: actual.cols,
                                    rows: actual.rows,
                                    error: Some(failure.to_string()),
                                }
                            }
                        }
                    }
                    None => error(Some(request_id), ErrorCode::NotFound, "run was not found"),
                }
            }
            Request::Stop { request_id, run } => match self.session(&run) {
                Some(session) => match session.stop() {
                    Ok(stopped) => Response::Stopped {
                        request_id,
                        run,
                        stopped,
                    },
                    Err(failure) => {
                        error(Some(request_id), ErrorCode::Internal, &failure.to_string())
                    }
                },
                None => error(Some(request_id), ErrorCode::NotFound, "run was not found"),
            },
            Request::RetireIfIdle { request_id } => {
                let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
                let active_runs: Vec<_> = state
                    .sessions
                    .iter()
                    .filter_map(|(run, session)| session.is_live().then_some(run.clone()))
                    .collect();
                let creating = state.active_creates > 0;
                if !active_runs.is_empty() || creating {
                    Response::RetireResult {
                        request_id,
                        owner_id: self.owner_id,
                        retired: false,
                        active_runs,
                        creating,
                    }
                } else {
                    state.retired = true;
                    Response::RetireResult {
                        request_id,
                        owner_id: self.owner_id,
                        retired: true,
                        active_runs,
                        creating: false,
                    }
                }
            }
        }
    }

    fn session(&self, run: &RunRef) -> Option<Arc<Session>> {
        self.state
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .sessions
            .get(run)
            .cloned()
    }

    fn create(&self, request_id: Uuid, spec: CreateSpec) -> Response {
        if let Err(failure) = spec.validate() {
            return error(
                Some(request_id),
                ErrorCode::InvalidArgument,
                &failure.to_string(),
            );
        }
        let fingerprint = match spec.fingerprint() {
            Ok(value) => value,
            Err(failure) => {
                return error(Some(request_id), ErrorCode::Internal, &failure.to_string());
            }
        };
        let request_fingerprint = fingerprint_request(&Request::Create {
            request_id,
            spec: spec.clone(),
        });
        {
            let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
            if state.retired {
                return error(
                    Some(request_id),
                    ErrorCode::Unavailable,
                    "runner is retired",
                );
            }
            if let Some(response) = cached_request(&mut state, request_id, &request_fingerprint) {
                return response;
            }
            if let Some((previous, run)) = state.operations.get(&spec.operation_key) {
                let response = if previous != &fingerprint {
                    error(
                        Some(request_id),
                        ErrorCode::Conflict,
                        "operation key reused with different create parameters",
                    )
                } else {
                    match state.sessions.get(run) {
                        Some(session) => Response::Created {
                            request_id,
                            run: session.info(),
                            replayed: true,
                        },
                        None => error(
                            Some(request_id),
                            ErrorCode::Unavailable,
                            "previous operation result is no longer retained",
                        ),
                    }
                };
                state
                    .requests
                    .insert(request_id, request_fingerprint, response.clone());
                return response;
            }
            if let Some(previous) = state.pending_operations.get(&spec.operation_key) {
                return if previous == &fingerprint {
                    Response::OperationPending {
                        request_id,
                        owner_id: self.owner_id,
                    }
                } else {
                    error(
                        Some(request_id),
                        ErrorCode::Conflict,
                        "operation key reused with different create parameters",
                    )
                };
            }
            prune_completed(&mut state);
            if state.sessions.len() + state.active_creates >= MAX_RETAINED_RUNS {
                return error(
                    Some(request_id),
                    ErrorCode::Unavailable,
                    "Runner session capacity is full",
                );
            }
            state
                .pending_operations
                .insert(spec.operation_key, fingerprint);
            state.active_creates += 1;
        }

        let spawned = Session::spawn(&spec);
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        state.pending_operations.remove(&spec.operation_key);
        let (response, cache_response) = match spawned {
            Ok(session) if !state.retired => {
                let run = session.info();
                state
                    .operations
                    .insert(spec.operation_key, (fingerprint, run.run.clone()));
                state.sessions.insert(run.run.clone(), session);
                (
                    Response::Created {
                        request_id,
                        run,
                        replayed: false,
                    },
                    true,
                )
            }
            Ok(session) => {
                // 关闭流程等待在途创建。即使超过等待时限，也要停止迟到的子进程。
                drop(state);
                if let Err(error) = session.stop() {
                    eprintln!("ERROR terminal-pty retired during create; stop failed: {error:#}");
                }
                state = self.state.lock().unwrap_or_else(|error| error.into_inner());
                state.sessions.insert(session.info().run, session);
                (
                    error(
                        Some(request_id),
                        ErrorCode::Unavailable,
                        "runner retired during create",
                    ),
                    true,
                )
            }
            Err(failure) => (
                error(Some(request_id), ErrorCode::Internal, &failure.to_string()),
                false,
            ),
        };
        state.active_creates = state.active_creates.saturating_sub(1);
        if cache_response {
            state
                .requests
                .insert(request_id, request_fingerprint, response.clone());
        }
        response
    }
}

fn prune_completed(state: &mut State) {
    if state.sessions.len() < MAX_RETAINED_RUNS {
        return;
    }
    let mut completed: Vec<_> = state
        .sessions
        .iter()
        .filter_map(|(run, session)| {
            let info = session.info();
            (info.state == crate::model::RunState::Exited
                || info.state == crate::model::RunState::Stopped)
                .then_some((
                    info.started_at_unix_ms,
                    run.clone(),
                    session.output_drained(),
                ))
        })
        .filter(|(_, _, drained)| *drained)
        .collect();
    completed.sort_by_key(|(started, _, _)| *started);
    for (_, run, _) in completed {
        if state.sessions.len() < MAX_RETAINED_RUNS {
            break;
        }
        state.sessions.remove(&run);
        state
            .operations
            .retain(|_, (_, recorded_run)| recorded_run != &run);
    }
}

fn cached_request(state: &mut State, id: Uuid, fingerprint: &[u8; 32]) -> Option<Response> {
    match state.requests.get(id, fingerprint) {
        Ok(response) => response,
        Err(_) => Some(error(
            Some(id),
            ErrorCode::Conflict,
            "request id reused with different input",
        )),
    }
}

fn fingerprint_request<T: Serialize>(value: &T) -> [u8; 32] {
    Sha256::digest(serde_json::to_vec(value).unwrap_or_default()).into()
}

fn error(request_id: Option<Uuid>, code: ErrorCode, message: &str) -> Response {
    Response::Error {
        request_id,
        code,
        message: message.to_owned(),
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::model::CreateSpec;
    use std::{
        os::unix::fs::PermissionsExt,
        thread,
        time::{Duration, Instant},
    };

    #[test]
    fn stop_all_retires_runner_and_waits_for_active_creates() {
        let service = Arc::new(RunnerService::new(Uuid::new_v4(), Uuid::new_v4()));
        service
            .state
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .active_creates = 1;
        let stopping = {
            let service = Arc::clone(&service);
            thread::spawn(move || service.stop_all())
        };
        let deadline = Instant::now() + Duration::from_secs(2);
        while !service.is_retired() {
            assert!(Instant::now() < deadline, "Runner was not marked retired");
            thread::sleep(Duration::from_millis(1));
        }
        assert!(
            !stopping.is_finished(),
            "shutdown must wait for the active create"
        );
        service
            .state
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .active_creates = 0;
        stopping.join().unwrap().unwrap();
    }

    #[test]
    fn transient_spawn_failure_is_not_cached_and_same_request_can_retry() {
        let directory = tempfile::tempdir().unwrap();
        let program = directory.path().join("session-shell");
        let operation_key = Uuid::new_v4();
        let request_id = Uuid::new_v4();
        let spec = CreateSpec {
            operation_key,
            program: program.to_string_lossy().into_owned(),
            args: vec![],
            cwd: Some(directory.path().to_string_lossy().into_owned()),
            cols: 80,
            rows: 24,
        };
        let service = RunnerService::new(Uuid::new_v4(), Uuid::new_v4());
        let request = || Request::Create {
            request_id,
            spec: spec.clone(),
        };

        assert!(matches!(
            service.handle(request()),
            Response::Error {
                code: ErrorCode::Internal,
                ..
            }
        ));
        std::fs::write(&program, "#!/bin/sh\nprintf 'READY\\n'\n").unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700)).unwrap();
        let Response::Created { run, .. } = service.handle(request()) else {
            panic!("same request should retry a transient spawn failure");
        };
        let deadline = Instant::now() + Duration::from_secs(5);
        while service
            .session(&run.run)
            .is_some_and(|session| session.is_live())
        {
            assert!(
                Instant::now() < deadline,
                "retry-created PTY process did not exit"
            );
            thread::sleep(Duration::from_millis(10));
        }
    }
}
