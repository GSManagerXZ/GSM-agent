use super::*;
use crate::wire::Command;
use std::sync::{Arc, Barrier};

fn open(root: &tempfile::TempDir) -> Arc<Service> {
    Arc::new(Service::open(root.path(), Uuid::new_v4(), false).unwrap())
}

fn invoke(action: &str, input: Value) -> Command {
    serde_json::from_value(json!({"kind":"invoke","action":action,"input":input,"task_id":null}))
        .unwrap()
}

fn definition(root: &tempfile::TempDir, id: Uuid) -> Value {
    json!({"instanceId":id,"name":"edit","config":{"mode":"native","program":"fixture",
        "args":[],"cwd":root.path().join("absent-game")}})
}

fn create(service: &Arc<Service>, root: &tempfile::TempDir) -> Uuid {
    let id = Uuid::new_v4();
    let mut input = definition(root, id);
    input.as_object_mut().unwrap().remove("instanceId");
    input["createId"] = json!(id);
    input["name"] = json!("before");
    let created = service
        .dispatch(invoke("instance.save", input), true)
        .unwrap();
    assert_eq!(created["revision"], 1);
    id
}

fn edit(root: &tempfile::TempDir, id: Uuid, key: Uuid) -> Command {
    Command::Edit {
        request_id: key.to_string(),
        input: definition(root, id),
    }
}

fn resolve(id: Uuid, key: Uuid, revision: u64) -> Command {
    invoke(
        "instance.resolveSave",
        json!({"instanceId":id,"saveRequestId":key,"revision":revision}),
    )
}

#[test]
fn seal_first_blocks_delayed_and_legacy_edits_even_after_reopen() {
    let root = tempfile::tempdir().unwrap();
    let service = open(&root);
    let id = create(&service, &root);
    let key = Uuid::new_v4();
    let late = edit(&root, id, key);
    let legacy = invoke("instance.save", definition(&root, id));
    let receipt = json!({"instanceId":id,"saveRequestId":key,"revision":1,"unchanged":true});
    assert_eq!(
        service.dispatch(resolve(id, key, 1), true).unwrap(),
        receipt
    );
    assert!(service.dispatch(late, true).is_err());
    assert!(service.dispatch(legacy, false).is_err());
    let second = create(&service, &root);
    assert!(service.dispatch(resolve(second, key, 1), true).is_err());
    assert!(service.dispatch(edit(&root, second, key), true).is_err());
    assert!(
        service
            .dispatch(invoke("instance.save", definition(&root, second)), true)
            .is_ok()
    );
    drop(service);

    let service = open(&root);
    assert_eq!(
        service.dispatch(resolve(id, key, 1), true).unwrap(),
        receipt
    );
    assert!(service.dispatch(edit(&root, id, key), true).is_err());
    assert!(
        service
            .dispatch(invoke("instance.save", definition(&root, id)), true)
            .is_err()
    );
    let before = service
        .dispatch(invoke("instance.get", json!({"instanceId":id})), true)
        .unwrap();
    assert_eq!(before["name"], "before");
    assert_eq!(before["state"], "stopped");
    assert_eq!(before["revision"], 1);
    assert!(before.get("run").is_none());
    assert!(!root.path().join("absent-game").exists());
    let data = store::read_data(root.path()).unwrap();
    assert!(data.runs.is_empty() && data.operations.is_empty());
    assert_eq!(data.save_requests.len(), 1);
    let saved = service
        .dispatch(edit(&root, id, Uuid::new_v4()), true)
        .unwrap();
    assert_eq!(saved["revision"], 2);
    assert!(service.dispatch(resolve(id, key, 1), true).is_err());
    assert!(service.dispatch(resolve(id, key, 2), true).is_err());
    assert!(service.dispatch(edit(&root, id, key), true).is_err());
}

#[test]
fn mismatched_index_cannot_redirect_a_legacy_edit_to_the_sealed_instance() {
    let root = tempfile::tempdir().unwrap();
    let service = open(&root);
    let id = create(&service, &root);
    let other = create(&service, &root);
    service
        .dispatch(resolve(id, Uuid::new_v4(), 1), true)
        .unwrap();
    service
        .inner
        .lock()
        .unwrap()
        .data
        .instances
        .get_mut(&other)
        .unwrap()
        .instance_id = id;
    assert!(
        service
            .dispatch(invoke("instance.save", definition(&root, other)), true)
            .is_err()
    );
    assert_eq!(
        store::read_data(root.path()).unwrap().instances[&id].revision,
        1
    );
}

#[test]
fn save_first_never_confirms_unchanged_even_with_a_different_target_or_revision() {
    let root = tempfile::tempdir().unwrap();
    let service = open(&root);
    let id = create(&service, &root);
    let other = create(&service, &root);
    let key = Uuid::new_v4();
    assert_eq!(
        service.dispatch(edit(&root, id, key), true).unwrap()["revision"],
        2
    );
    assert!(service.dispatch(resolve(id, key, 1), true).is_err());
    drop(service);
    let service = open(&root);
    assert!(service.dispatch(resolve(id, key, 2), true).is_err());
    assert!(service.dispatch(resolve(other, key, 1), true).is_err());
    assert!(matches!(
        store::read_data(root.path()).unwrap().save_requests[&key],
        SaveRecord::Applied
    ));
    assert!(
        service
            .dispatch(invoke("instance.save", definition(&root, id)), true)
            .is_ok()
    );
}

#[test]
fn save_and_resolution_compete_for_one_persistent_outcome() {
    let root = tempfile::tempdir().unwrap();
    let service = open(&root);
    for _ in 0..8 {
        let id = create(&service, &root);
        let key = Uuid::new_v4();
        let gate = Barrier::new(3);
        let (saved, sealed) = std::thread::scope(|scope| {
            let lock = service.inner.lock().unwrap();
            let a = scope.spawn(|| {
                let command = edit(&root, id, key);
                gate.wait();
                service.dispatch(command, true)
            });
            let b = scope.spawn(|| {
                let command = resolve(id, key, 1);
                gate.wait();
                service.dispatch(command, true)
            });
            gate.wait();
            drop(lock);
            (a.join().unwrap(), b.join().unwrap())
        });
        assert_ne!(saved.is_ok(), sealed.is_ok());
        let data = store::read_data(root.path()).unwrap();
        assert_eq!(
            data.instances[&id].revision,
            if saved.is_ok() { 2 } else { 1 }
        );
        assert_eq!(
            matches!(data.save_requests[&key], SaveRecord::Applied),
            saved.is_ok()
        );
        assert!(service.dispatch(edit(&root, id, key), true).is_err());
        assert_eq!(
            service.dispatch(resolve(id, key, 1), true).is_ok(),
            sealed.is_ok()
        );
    }
}

#[test]
fn bad_identity_version_offline_and_stale_disk_never_produce_a_receipt() {
    let root = tempfile::tempdir().unwrap();
    let service = open(&root);
    let id = create(&service, &root);
    let key = Uuid::new_v4();
    let input = json!({"instanceId":id,"saveRequestId":key,"revision":1.0});
    assert!(ResolveSave::parse(input.clone()).is_ok());
    for (field, bad) in [
        ("instanceId", json!(Uuid::nil())),
        ("saveRequestId", json!(Uuid::nil())),
        ("instanceId", json!(Uuid::new_v4())),
        ("saveRequestId", json!("bad")),
        ("revision", json!(0)),
        ("revision", json!(2)),
        ("revision", json!(1.1)),
        ("revision", json!("1")),
        ("revision", json!(1_u64 << 53)),
        ("extra", json!(true)),
    ] {
        let mut invalid = input.clone();
        invalid[field] = bad;
        assert!(
            service
                .dispatch(invoke("instance.resolveSave", invalid), true)
                .is_err()
        );
    }
    assert!(crate::service::fallback(root.path(), "instance.resolveSave", input).is_err());
    let mut data = store::read_data(root.path()).unwrap();
    assert!(data.save_requests.is_empty());
    data.instances.get_mut(&id).unwrap().revision += 1;
    store::persist(root.path(), &data).unwrap();
    assert!(service.dispatch(resolve(id, key, 1), true).is_err());
    data.instances.get_mut(&id).unwrap().revision = 1;
    data.instances.get_mut(&id).unwrap().instance_id = Uuid::new_v4();
    store::persist(root.path(), &data).unwrap();
    assert!(service.dispatch(resolve(id, key, 1), true).is_err());
    assert!(
        store::read_data(root.path())
            .unwrap()
            .save_requests
            .is_empty()
    );
}

#[cfg(windows)]
#[test]
fn failed_atomic_replace_does_not_publish_a_seal() {
    use std::os::windows::fs::OpenOptionsExt;
    let root = tempfile::tempdir().unwrap();
    let service = open(&root);
    let id = create(&service, &root);
    let key = Uuid::new_v4();
    let hold = std::fs::OpenOptions::new()
        .read(true)
        .share_mode(windows_sys::Win32::Storage::FileSystem::FILE_SHARE_READ)
        .open(store::directory(root.path()).join("instances.json"))
        .unwrap();
    let error = service.dispatch(resolve(id, key, 1), true).unwrap_err();
    assert!(error.message.contains("封存原保存请求失败"));
    drop(hold);
    assert!(
        store::read_data(root.path())
            .unwrap()
            .save_requests
            .is_empty()
    );
    assert!(service.dispatch(edit(&root, id, key), true).is_ok());
}
