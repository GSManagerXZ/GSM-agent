use super::{model::*, store::Store};
use tempfile::tempdir;
use uuid::Uuid;

#[test]
fn ports_decode_integral_protobuf_struct_numbers_without_truncation() {
    use prost::Message;
    use prost_types::{Struct, Value, value::Kind};

    fn decode_ports(host: f64, container: f64) -> Result<Port, serde_json::Error> {
        let wire = Struct {
            fields: [("hostPort", host), ("containerPort", container)]
                .into_iter()
                .map(|(key, value)| {
                    (
                        key.into(),
                        Value {
                            kind: Some(Kind::NumberValue(value)),
                        },
                    )
                })
                .collect(),
        }
        .encode_to_vec();
        let fields = Struct::decode(wire.as_slice()).unwrap().fields;
        // 节点的 Struct 解码将 NumberValue 转为 serde_json 浮点数。
        let fields = fields
            .into_iter()
            .map(|(key, value)| {
                let Some(Kind::NumberValue(value)) = value.kind else {
                    unreachable!()
                };
                (
                    key,
                    serde_json::Value::Number(serde_json::Number::from_f64(value).unwrap()),
                )
            })
            .collect();
        serde_json::from_value(serde_json::Value::Object(fields))
    }

    let ports = decode_ports(123.0, 65535.0).unwrap();
    assert_eq!((ports.host_port, ports.container_port), (123, 65535));
    assert_eq!(decode_ports(1.0, 80.0).unwrap().host_port, 1);
    for invalid in [0.0, -1.0, 123.5, 65536.0] {
        assert!(decode_ports(invalid, 80.0).is_err(), "hostPort {invalid}");
        assert!(
            decode_ports(80.0, invalid).is_err(),
            "containerPort {invalid}"
        );
    }
    assert!(serde_json::from_str::<Port>(r#"{"hostPort":65535,"containerPort":1}"#).is_ok());
    assert!(serde_json::from_str::<Port>(r#"{"hostPort":-1,"containerPort":1}"#).is_err());
    assert!(serde_json::from_str::<Port>(r#"{"hostPort":"123","containerPort":1}"#).is_err());
}

#[test]
fn a_second_worker_cannot_lock_existing_operations() {
    let root = tempdir().unwrap();
    let first = Store::new(root.path()).unwrap();
    let second = Store::new(root.path()).unwrap();
    let guard = first.lock().unwrap();
    assert!(second.lock().is_err());
    drop(guard);
    assert!(second.lock().is_ok());
}

#[test]
fn replacement_worker_reads_intent_and_retirement_fence() {
    let root = tempdir().unwrap();
    let first = Store::new(root.path()).unwrap();
    let guard = first.lock().unwrap();
    let mut data = guard.read().unwrap();
    data.retiring = true;
    data.operations.insert(
        "task-1".into(),
        Operation {
            instance_id: Uuid::new_v4(),
            digest: "original".into(),
            phase: Some(Phase::Starting { before: None }),
            result: None,
        },
    );
    guard.write(&data).unwrap();
    drop(guard);
    let next = Store::new(root.path())
        .unwrap()
        .lock()
        .unwrap()
        .read()
        .unwrap();
    assert!(next.retiring);
    assert!(matches!(
        next.operations["task-1"].phase,
        Some(Phase::Starting { before: None })
    ));
}

#[test]
fn started_at_has_nanosecond_identity_and_no_never_started_identity() {
    let x = super::reconcile::start_time("2026-12-06T00:00:00.000000001Z").unwrap();
    let y = super::reconcile::start_time("2026-12-06T00:00:00.000000002Z").unwrap();
    assert_ne!(x, y);
    assert_eq!(
        x,
        super::reconcile::start_time("2026-12-06T08:00:00.000000001+08:00").unwrap()
    );
    assert_eq!(
        super::reconcile::start_time("0001-01-01T00:00:00Z").unwrap(),
        None
    );
    assert!(super::reconcile::start_time("broken").is_err());
}

#[test]
fn saved_docker_options_preserve_legacy_digest_input_and_reject_invalid_values() {
    let legacy = r#"{"mode":"docker","image":"probe","args":[],"ports":[{"hostPort":9000,"containerPort":80}],"mounts":[]}"#;
    let mut config: Config = serde_json::from_str(legacy).unwrap();
    assert_eq!(config.ports[0].protocol, PortProtocol::Tcp);
    assert_eq!(serde_json::to_string(&config).unwrap(), legacy);
    config.ports[0].protocol = PortProtocol::Udp;
    config.env.insert("EXAMPLE".into(), "a=b $literal".into());
    config.working_dir = Some("/game data".into());
    assert!(config.validate().is_ok());
    let encoded = serde_json::to_value(&config).unwrap();
    assert_eq!(encoded["ports"][0]["protocol"], "udp");
    assert_eq!(encoded["env"]["EXAMPLE"], "a=b $literal");
    assert_eq!(encoded["workingDir"], "/game data");
    for bad_key in ["", "key=value", "key\0value"] {
        let mut bad = config.clone();
        bad.env.insert(bad_key.into(), String::new());
        assert!(bad.validate().is_err());
    }
    config.working_dir = Some("relative".into());
    assert!(config.validate().is_err());
    assert!(
        serde_json::from_str::<Port>(r#"{"hostPort":9000,"containerPort":80,"protocol":"sctp"}"#)
            .is_err()
    );
}

#[test]
fn root_and_dotdot_mounts_are_accepted_without_rewriting() {
    let mut config: Config = serde_json::from_value(serde_json::json!({
        "mode":"docker", "image":"probe", "args":["a & b", "'c'"],
        "mounts":[{"source":"/", "target":"/data"}, {"source":"/srv/a/../b", "target":"/other"}]
    }))
    .unwrap();
    assert!(config.validate().is_ok());
    assert_eq!(config.mounts[1].source, "/srv/a/../b");
    config.mounts[0].source = "relative".into();
    assert!(config.validate().is_err());
}

#[test]
fn reconnect_keeps_run_id_but_external_restart_replaces_it() {
    let mut entry = Entry {
        instance: Instance {
            instance_id: Uuid::new_v4(),
            name: "probe".into(),
            revision: 1,
            state: State::Stopped,
            config: serde_json::from_value(serde_json::json!({"mode":"docker","image":"probe"}))
                .unwrap(),
            run: None,
            error: None,
        },
        binding: None,
        history: Default::default(),
        events: Default::default(),
        event_state: Default::default(),
        manual_stop_run_id: None,
        last_handled_crash_run_id: None,
    };
    let mut observed = crate::engine::ContainerInspect {
        id: "a".repeat(64),
        image: "probe".into(),
        user: None,
        isolated: false,
        labels: Default::default(),
        tty: true,
        open_stdin: true,
        stdin_once: false,
        auto_remove: false,
        network_mode: "bridge".into(),
        cpuset_cpus: String::new(),
        limits: Default::default(),
        mounts: None,
        state: serde_json::from_value(serde_json::json!({
            "Status":"running", "Running":true, "Restarting":false, "Paused":false,
            "Dead":false, "OOMKilled":false, "StartedAt":"2026-12-06T00:00:00Z",
            "FinishedAt":"0001-01-01T00:00:00Z", "Error":"", "ExitCode":0
        }))
        .unwrap(),
    };
    let observe = crate::reconcile::observe_run;
    assert!(observe(&mut entry, Some(&observed)).unwrap());
    let first = entry.instance.run.as_ref().unwrap().run_id;
    assert!(!observe(&mut entry, Some(&observed)).unwrap());
    observed.state.started_at = "2026-12-06T00:00:01Z".into();
    assert!(observe(&mut entry, Some(&observed)).unwrap());
    assert_ne!(entry.instance.run.as_ref().unwrap().run_id, first);
    assert_eq!(entry.history[&first].state, State::Exited);
    assert_eq!(entry.history[&first].exit_code, None);
}
