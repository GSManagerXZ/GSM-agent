use super::*;
use serde_json::json;

#[test]
fn entry_and_page_tail_match_internal_wire() {
    let value = json!({
        "name":"a.txt", "path":"/a.txt", "kind":"file", "size":u64::MAX,
        "identity":"id", "revision":"rev", "modifiedMs":-42
    });
    let entry: Entry = serde_json::from_value(value.clone()).unwrap();
    assert_eq!(entry.kind, EntryKind::File);
    assert_eq!(entry.size, u64::MAX);
    assert_eq!(entry.modified_ms, Some(-42));
    assert_eq!(serde_json::to_value(entry).unwrap(), value);
    assert_eq!(
        serde_json::to_value(PageTail {
            generation: "g".into(),
            next_cursor: Some("c".into())
        })
        .unwrap(),
        json!({"generation":"g", "nextCursor":"c"})
    );
    assert_eq!(
        serde_json::to_value(PageTail {
            generation: "g".into(),
            next_cursor: None
        })
        .unwrap(),
        json!({"generation":"g"})
    );
}

#[test]
fn write_dispositions_and_cancel_match_external_tags() {
    for (disposition, expected) in [
        (WriteDisposition::CreateNew, json!("createNew")),
        (WriteDisposition::Replace, json!("replace")),
        (
            WriteDisposition::IfRevision("r1".into()),
            json!({"ifRevision":"r1"}),
        ),
    ] {
        let params = WriteParams {
            path: "/a".into(),
            generation: "g".into(),
            disposition,
        };
        let object = encode(&params).unwrap();
        assert_eq!(
            Value::Object(object.clone()),
            json!({"path":"/a", "generation":"g", "disposition":expected})
        );
        assert_eq!(decode::<WriteParams>(object).unwrap(), params);
    }
    assert_eq!(
        serde_json::to_value(Cancel { cancel: true }).unwrap(),
        json!({"cancel":true})
    );
    assert_eq!(
        serde_json::to_value(wire::WriteCommit { commit: false }).unwrap(),
        json!({"commit":false})
    );
}

#[test]
fn import_exposes_all_operations_and_preserves_explicit_remote_errors() {
    let cap = import();
    assert_eq!(cap.operations.len(), 10);
    for operation in OPERATIONS {
        assert!(cap.matches("file.manager", "file.manager.fs", 1, operation));
    }
    for code in [
        "missing",
        "disabled",
        "notReady",
        "incompatible",
        "cancelled",
        "invalidArgument",
        "outcomeUnknown",
    ] {
        let error = BridgeError::new(code, "original");
        assert_eq!(uncertain_if_unavailable(error.clone()), error);
    }
    let lost = uncertain_if_unavailable(BridgeError::new("unavailable", "transport closed"));
    assert_eq!(lost.code, "outcomeUnknown");
    assert!(lost.message.contains("transport closed"));
}
