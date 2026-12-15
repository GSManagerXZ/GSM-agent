//! 用同一段 Engine 历史中的附着事件界定启动；时间仅做一致性检查，不按时间切日志。
use serde::Deserialize;

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Event {
    Attach(u64),
    Start(u64),
    Die,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Message {
    #[serde(rename = "Type")]
    kind: String,
    actor: Actor,
    action: String,
    #[serde(rename = "timeNano")]
    at: u64,
}

#[derive(Deserialize)]
struct Actor {
    #[serde(rename = "ID")]
    id: String,
}

pub(crate) fn decode(bytes: &[u8], id: &str, since: u64, until: u64) -> Option<Vec<Event>> {
    if since >= until {
        return None;
    }
    let mut events = Vec::new();
    let mut last = since;
    for item in serde_json::Deserializer::from_slice(bytes).into_iter::<Message>() {
        let item = item.ok()?;
        if item.kind != "container"
            || item.actor.id != id
            || item.at <= last
            || item.at > until
            || events.len() >= 3
        {
            return None;
        }
        last = item.at;
        events.push(match item.action.as_str() {
            "attach" => Event::Attach(last),
            "start" => Event::Start(last),
            "die" => Event::Die,
            _ => return None,
        });
    }
    Some(events)
}

pub(crate) fn confirmed(
    events: &[Event],
    anchor: u64,
    sent: u64,
    started: u64,
    exited: bool,
) -> bool {
    // Moby 只保留全局最近 256 个事件；原锚点丢失时即使最后只看到一个 start 也不能认领。
    let [Event::Attach(a), Event::Start(s), rest @ ..] = events else {
        return false;
    };
    *a == anchor
        && anchor < sent
        && sent <= started
        && started <= *s
        && (matches!(rest, [Event::Die]) || (!exited && rest.is_empty()))
}

#[cfg(test)]
mod tests {
    use super::{Event::*, *};

    #[test]
    fn one_start_after_original_anchor_only() {
        let accept = |events: &[Event]| confirmed(events, 100, 102, 103, false);
        assert!(accept(&[Attach(100), Start(104)]));
        assert!(accept(&[Attach(100), Start(104), Die]));
        assert!(!confirmed(&[Attach(100), Start(104)], 100, 102, 103, true));
        assert!(!accept(&[Start(104), Die]));
        assert!(!accept(&[Attach(101), Start(104)]));
        assert!(!accept(&[Attach(100), Start(101), Die, Start(104)]));
        assert!(!accept(&[Attach(100), Attach(101), Start(104)]));
        assert!(!accept(&[Attach(100), Start(101)]));
    }

    #[test]
    fn decode_only_exact_container_and_ordered_nanoseconds() {
        let id = "a".repeat(64);
        let line = |action: &str, at: u64| {
            serde_json::json!({"Actor":{"ID":id},"Type":"container","Action":action,"timeNano":at})
                .to_string()
        };
        let stamp = 1_789_000_000_000_000_000;
        let attach = line("attach", stamp + 1);
        let pair = format!("{attach}\n{}\n", line("start", stamp + 2));
        assert_eq!(
            decode(pair.as_bytes(), &id, stamp, stamp + 3),
            Some(vec![Attach(stamp + 1), Start(stamp + 2)])
        );
        assert!(decode(pair.as_bytes(), &id[..12], stamp, stamp + 3).is_none());
        for after in [
            line("start", stamp),
            line("start", stamp + 1),
            line("die", stamp + 4),
            line("restart", stamp + 2),
            "{".into(),
        ] {
            assert!(
                decode(
                    format!("{attach}\n{after}").as_bytes(),
                    &id,
                    stamp,
                    stamp + 3
                )
                .is_none()
            );
        }
    }
}
