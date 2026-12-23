use gsm_plugin_sdk::{Action, Call, CallError, Object};
use serde_json::{Value, json};

pub const CLIENT_TASKS: [&str; 4] = [
    "tunnel.client.install",
    "tunnel.client.checkUpdate",
    "tunnel.client.update",
    "tunnel.client.uninstall",
];
pub const TASKS: [&str; 8] = [
    CLIENT_TASKS[0],
    CLIENT_TASKS[1],
    CLIENT_TASKS[2],
    CLIENT_TASKS[3],
    "tunnel.target.verify",
    "tunnel.create",
    "tunnel.setEnabled",
    "tunnel.delete",
];
fn object(fields: Value, optional: &[&str]) -> Value {
    let required = fields
        .as_object()
        .unwrap()
        .keys()
        .filter(|k| !optional.contains(&k.as_str()))
        .collect::<Vec<_>>();
    json!({"type":"object","properties":fields,"required":required,"additionalProperties":false})
}
fn array(items: Value) -> Value {
    json!({"type":"array","items":items})
}
pub fn actions() -> Vec<Action> {
    let provider = json!({"type":"string","const":"frp"});
    let text = json!({"type":"string"});
    let flag = json!({"type":"boolean"});
    let id = json!({"type":"string","minLength":1,"maxLength":128});
    let port = json!({"type":"integer","minimum":1,"maximum":65535});
    let protocol = json!({"type":"string","enum":["tcp","udp"]});
    let tls = json!({"type":"string","enum":["system","customCa","encryptionOnly"]});
    let observation = |mut v: Value| {
        v["state"] = json!({"enum":["pending","online","disabled","offline","error","unknown"]});
        for key in ["reason", "generation", "observedAt"] {
            v[key] = text.clone();
        }
        object(v, &[])
    };
    let common = object(json!({"providerId":provider}), &[]);
    let release = object(
        json!({"tag":text,"version":text,"releaseId":id,"assetId":id,"asset":text,"archiveSha256":text,"size":{"type":"integer"}}),
        &[],
    );
    let candidate = object(
        json!({"release":release,"candidateId":id,"checkedAt":text,"currentVersion":text,"updateAvailable":flag}),
        &[],
    );
    let client = object(
        json!({"providerId":provider,"installed":flag,"available":flag,"version":text,"sha256":text,"cleanupPending":flag,"release":{"oneOf":[release,{"type":"null"}]},"lastCheck":{"oneOf":[candidate,{"type":"null"}]}}),
        &[],
    );
    let target = observation(
        json!({"providerId":provider,"targetId":id,"name":text,"serverAddress":text,"serverPort":port,"tlsMode":tls,"revision":id,"warning":text}),
    );
    let mapping = json!({"providerId":provider,"targetId":id,"targetRevision":id,"tunnelId":id,"protocol":protocol,"localAddress":text,"localPort":port,"publicPort":port});
    let mut tunnel = mapping.clone();
    tunnel["enabled"] = flag.clone();
    tunnel["deleting"] = flag.clone();
    tunnel["revision"] = id.clone();
    tunnel["requestId"] = text.clone();
    let tunnel = observation(tunnel);
    let removed = object(
        json!({"providerId":provider,"targetId":id,"tunnelId":id,"requestId":text,"revision":id,"observedAt":text,"generation":text,"deleted":{"const":true},"localRevoked":{"const":true},"upstreamConfirmed":{"const":false}}),
        &[],
    );
    let capabilities = object(
        json!({"providerId":provider,"protocols":array(protocol),"requiresClient":flag,"requiresTarget":flag,"platforms":array(text.clone())}),
        &[],
    );
    [
        ("tunnel.providers.list",object(json!({}),&[]),object(json!({"providers":array(capabilities)}),&[])),
        ("tunnel.client.get",common.clone(),client.clone()),("tunnel.client.install",common.clone(),client.clone()),
        ("tunnel.client.checkUpdate",common.clone(),client.clone()),
        ("tunnel.client.update",object(json!({"providerId":provider,"candidateId":id,"expectedVersion":id}),&[]),client.clone()),
        ("tunnel.client.uninstall",object(json!({"providerId":provider,"expectedVersion":id}),&[]),client),
        ("tunnel.targets.list",common,object(json!({"targets":array(target.clone())}),&[])),
        ("tunnel.target.save",object(json!({"providerId":provider,"targetId":id,"name":text,"serverAddress":text,"serverPort":port,"tlsMode":tls,"serverName":text,"caPem":{"type":"string","writeOnly":true},"token":{"type":"string","writeOnly":true},"expectedRevision":id}),&["expectedRevision","token","serverName","caPem"]),target.clone()),
        ("tunnel.target.verify",object(json!({"providerId":provider,"targetId":id,"targetRevision":id}),&[]),target),
        ("tunnel.list",object(json!({"providerId":provider,"targetId":id,"tunnelId":id}),&["targetId","tunnelId"]),object(json!({"tunnels":array(tunnel.clone()),"deleted":array(removed.clone())}),&[])),
        ("tunnel.create",object(mapping,&[]),tunnel.clone()),
        ("tunnel.setEnabled",object(json!({"providerId":provider,"tunnelId":id,"expectedRevision":id,"enabled":flag}),&[]),tunnel),
        ("tunnel.delete",object(json!({"providerId":provider,"tunnelId":id,"expectedRevision":id}),&[]),removed),
    ].into_iter().map(|(name,input,output)|Action{name:name.into(),input_schema:input.as_object().unwrap().clone(),output_schema:output.as_object().unwrap().clone()}).collect()
}

// gRPC Struct 的数字全是 double；只接受无损整数，不能直接截断后交给驱动。
pub fn input(call: &mut Call) -> Result<Object, CallError> {
    static ACTIONS: std::sync::LazyLock<Vec<Action>> = std::sync::LazyLock::new(actions);
    let schema = &ACTIONS
        .iter()
        .find(|a| a.name == call.action)
        .ok_or_else(CallError::unknown_action)?
        .input_schema;
    let invalid = || {
        CallError::invalid(
            "隧道动作参数缺失、格式错误或包含未知字段，请核对能力表、驱动和端口后重试",
        )
    };
    if schema["required"]
        .as_array()
        .unwrap()
        .iter()
        .any(|k| !call.input.contains_key(k.as_str().unwrap()))
    {
        return Err(invalid());
    }
    for (k, v) in &mut call.input {
        let field = &schema["properties"][k];
        match field["type"].as_str() {
            Some("integer") => {
                let n = v
                    .as_f64()
                    .filter(|n| n.fract() == 0.0 && (1.0..=65535.0).contains(n))
                    .ok_or_else(invalid)?;
                *v = json!(n as u16);
            }
            Some("string") if v.is_string() => {
                let s = v.as_str().unwrap();
                if field.get("minLength").is_some()
                    && (s.trim().is_empty()
                        || s.chars().count() > 128
                        || s.contains(char::is_control))
                {
                    return Err(invalid());
                }
                if field.get("const").is_some_and(|c| c != v)
                    || field["enum"].as_array().is_some_and(|a| !a.contains(v))
                {
                    return Err(invalid());
                }
            }
            Some("boolean") if v.is_boolean() => {}
            _ => return Err(invalid()),
        }
    }
    call.input.remove("providerId");
    Ok(std::mem::take(&mut call.input))
}
