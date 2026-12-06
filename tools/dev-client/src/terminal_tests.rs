use axum::{
    extract::ws::Message,
    http::{HeaderMap, HeaderValue, header},
};
use prost_reflect::DescriptorPool;
use tonic::Code;

use super::{decode_request, frame_kind, require_subprotocol, status_message};

#[test]
fn requires_one_exact_terminal_subprotocol() {
    let mut headers = HeaderMap::new();
    assert!(require_subprotocol(&headers).is_err());

    headers.insert(
        header::SEC_WEBSOCKET_PROTOCOL,
        HeaderValue::from_static("gsm-terminal-v1"),
    );
    assert!(require_subprotocol(&headers).is_ok());

    headers.insert(
        header::SEC_WEBSOCKET_PROTOCOL,
        HeaderValue::from_static("other, gsm-terminal-v1"),
    );
    assert!(require_subprotocol(&headers).is_ok());

    headers.insert(
        header::SEC_WEBSOCKET_PROTOCOL,
        HeaderValue::from_static("gsm-terminal-v1, gsm-terminal-v1"),
    );
    assert!(require_subprotocol(&headers).is_err());
}

#[test]
fn status_uses_grpc_numeric_code_and_fixed_reason() {
    let Message::Text(text) = status_message(Code::InvalidArgument) else {
        panic!("status must be a text frame");
    };
    let value: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert_eq!(value["status"]["code"], 3);
    assert_eq!(value["status"]["reason"], "终端请求无效");

    let Message::Text(text) = status_message(Code::Ok) else {
        panic!("status must be a text frame");
    };
    let value: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert_eq!(value["status"]["code"], 0);
}

#[test]
fn parses_terminal_frames_with_protobuf_json_uint64_and_bytes() {
    let pool = DescriptorPool::decode(gsm_node_api::DESCRIPTOR_SET).unwrap();
    let request = pool
        .get_message_by_name("gsm.agent.v1.TerminalRequest")
        .unwrap();
    let message = decode_request(
        &request,
        r#"{"input":{"id":"18446744073709551615","data":"AP8="}}"#,
    )
    .unwrap();
    let json = serde_json::to_value(&message).unwrap();
    assert_eq!(json["input"]["id"], "18446744073709551615");
    assert_eq!(json["input"]["data"], "AP8=");
    assert_eq!(frame_kind(&message, &request), Some("input"));

    let empty = decode_request(&request, "{}").unwrap();
    assert_eq!(frame_kind(&empty, &request), None);
    let repeated_open = decode_request(
        &request,
        r#"{"open":{"run":{"instanceId":"a","runId":"b"}}}"#,
    )
    .unwrap();
    assert_eq!(frame_kind(&repeated_open, &request), Some("open"));

    assert!(decode_request(&request, "[]").is_err());
    assert!(decode_request(&request, "not-json").is_err());
}
