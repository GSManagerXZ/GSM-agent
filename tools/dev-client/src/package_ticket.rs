use axum::http::Uri;
use serde_json::Value;

use crate::rpc::Reply;

const PREFIX: &str = "/gsm/package-upload/";

/// 只把本次经过节点鉴权的票据送给直传调用，不将地址放进高级回执。
pub(crate) fn constrain(reply: &mut Reply, endpoint: &str, direct: bool) {
    let Some(response) = reply.response.as_mut().and_then(Value::as_object_mut) else {
        return;
    };
    let url = response.remove("httpsUrl");
    if !direct || reply.code != Some("OK") {
        return;
    }
    let clean = url.as_ref().and_then(Value::as_str).and_then(|url| {
        let id = response.get("transferId")?.as_str()?;
        validate(endpoint, url, id)
    });
    match clean {
        Some((origin, url)) => {
            response.insert("httpsUrl".into(), Value::String(url));
            response.insert("directOrigin".into(), Value::String(origin));
        }
        None => {
            reply.phase = "response";
            reply.code = None;
            reply.reason =
                Some("节点返回的包上传票据不匹配已鉴权端点或传输 ID；未上传文件。".into());
        }
    }
}

fn key(value: &str) -> bool {
    value.len() == 32
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn authority(uri: &Uri) -> Option<(&str, &str, u16)> {
    let scheme = uri.scheme_str()?;
    let authority = uri.authority()?;
    let host = authority.host();
    if host.is_empty()
        || authority.as_str().contains('@')
        || (authority.as_str() != host && !matches!(authority.port_u16(), Some(1..)))
    {
        return None;
    }
    let default_port = match scheme {
        "https" => 443,
        "http" => 80,
        _ => return None,
    };
    Some((scheme, host, authority.port_u16().unwrap_or(default_port)))
}

fn validate(endpoint: &str, raw: &str, transfer_id: &str) -> Option<(String, String)> {
    if raw.contains('#') || !key(transfer_id) {
        return None;
    }
    let expected: Uri = endpoint.parse().ok()?;
    let (scheme, host, port) = authority(&expected)?;
    let received: Uri = raw.parse().ok()?;
    let (actual_scheme, actual_host, actual_port) = authority(&received)?;
    if actual_scheme != scheme
        || !actual_host.eq_ignore_ascii_case(host)
        || actual_port != port
        || received.query().is_some()
    {
        return None;
    }
    let path = received.path();
    let (id, ticket) = path.strip_prefix(PREFIX)?.split_once('/')?;
    if id != transfer_id || !key(ticket) {
        return None;
    }
    // 从已认证端点重建出站 origin，而不是信任票据中的原始 authority。
    let origin = format!("{scheme}://{}", expected.authority()?);
    let url = format!("{origin}{path}");
    Some((origin, url))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn grants_require_exact_authenticated_origin_and_scope() {
        let id = "a".repeat(32);
        let secret = "b".repeat(32);
        let path = format!("{PREFIX}{id}/{secret}");
        let endpoint = "https://node.test:4941";
        let good = format!("{endpoint}{path}");
        assert_eq!(
            validate(endpoint, &good, &id),
            Some((endpoint.into(), good.clone()))
        );
        assert!(
            validate(
                "https://node.test",
                &format!("https://NODE.test:443{path}"),
                &id
            )
            .is_some()
        );
        assert!(
            validate(
                "http://[::1]:4941",
                &format!("http://[::1]:4941{path}"),
                &id
            )
            .is_some()
        );
        for raw in [
            format!("http://node.test:4941{path}"),
            format!("https://node.test:444{path}"),
            format!("https://node.test.attacker:4941{path}"),
            format!("https://node.test:4941@other.test{path}"),
            format!("https://node.test:4941{path}?query"),
            format!("{good}#"),
            format!("{good}/extra"),
            good.replace("package-upload", "file-transfer"),
            good.replace(&id, &"c".repeat(32)),
        ] {
            assert!(validate(endpoint, &raw, &id).is_none(), "{raw}");
        }
        let mut reply = Reply::failure("rpc", Some("OK"), "", false);
        reply.response = Some(json!({"transferId":id,"httpsUrl":good}));
        let mut raw = reply.clone();
        constrain(&mut raw, endpoint, false);
        assert!(!serde_json::to_string(&raw).unwrap().contains(&secret));
        constrain(&mut reply, endpoint, true);
        assert_eq!(reply.response.unwrap()["httpsUrl"], good);
    }
}
