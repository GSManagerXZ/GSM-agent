use crate::catalog::{STAR, UA};
use anyhow::{Result, ensure};
use gsm_network_sdk::{Field, NetworkClient, RequestOptions};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    sync::Mutex,
    time::{Duration, Instant},
};
use tokio::sync::oneshot;
use uuid::Uuid;
use zeroize::Zeroizing;

type Secret = Zeroizing<String>;
struct Pending {
    id: Uuid,
    expires: Instant,
    send: oneshot::Sender<Secret>,
}
#[derive(Default)]
pub struct Broker(Mutex<HashMap<Uuid, Pending>>);
struct Guard<'a>(&'a Broker, Uuid);
impl Drop for Guard<'_> {
    fn drop(&mut self) {
        self.0.0.lock().unwrap().remove(&self.1);
    }
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Reply {
    task_id: Uuid,
    challenge_id: Uuid,
    boot_id: String,
    value: String,
}
impl Broker {
    pub async fn wait(&self, task: Uuid) -> Option<Secret> {
        let (send, rx) = oneshot::channel();
        let duration = Duration::from_secs(30);
        self.0.lock().unwrap().insert(
            task,
            Pending {
                id: Uuid::new_v4(),
                expires: Instant::now() + duration,
                send,
            },
        );
        let _guard = Guard(self, task);
        tokio::time::timeout(duration, rx).await.ok()?.ok()
    }
    pub fn status(&self, task: Uuid, boot: &str) -> Value {
        let map = self.0.lock().unwrap();
        let challenge=map.get(&task).filter(|p|p.expires>Instant::now()).map(|p| json!({"challengeId":p.id,"bootId":boot,"remainingMs":p.expires.saturating_duration_since(Instant::now()).as_millis()}));
        json!({"challenge":challenge})
    }
    pub fn respond(&self, r: Reply, boot: &str) -> Result<()> {
        let key = Secret::new(r.value);
        ensure!(
            r.boot_id == boot
                && !key.trim().is_empty()
                && key.len() <= 4096
                && !key.chars().any(char::is_control),
            "节点代次或星辰应答格式不符，请核对原任务"
        );
        let mut map = self.0.lock().unwrap();
        ensure!(
            map.get(&r.task_id)
                .is_some_and(|p| p.id == r.challenge_id && p.expires > Instant::now()),
            "挑战不匹配、已过期或已消费，不要重发"
        );
        ensure!(
            map.remove(&r.task_id).unwrap().send.send(key).is_ok(),
            "原任务已断开，不要重发"
        );
        Ok(())
    }
}
fn session(status: u16, body: &[u8], headers: &[Field]) -> Option<Secret> {
    if status != 200 || serde_json::from_slice::<Value>(body).ok()?["status"] != "ok" {
        return None;
    }
    let cookies = headers
        .iter()
        .filter(|h| h.name.eq_ignore_ascii_case("set-cookie"))
        .map(|h| h.value.split(';').next().unwrap().trim())
        .filter(|s| {
            s.split_once('=')
                .is_some_and(|(k, v)| !k.is_empty() && !v.is_empty())
                && !s.chars().any(char::is_control)
        })
        .collect::<Vec<_>>()
        .join("; ");
    (!cookies.is_empty()).then(|| Secret::new(cookies))
}
pub async fn cookie(net: &NetworkClient, key: Secret) -> Option<Secret> {
    let mut opts = RequestOptions::new(format!("{STAR}/api/v1/download-auth/session"), UA);
    opts.headers
        .push(Field::new("Content-Type", "application/json"));
    let body = serde_json::to_vec(&json!({"activation_code":key.as_str()})).ok()?;
    drop(key);
    let resp = net.request(opts, "POST", Some(body)).await.ok()?;
    session(resp.head.status, &resp.body, &resp.head.headers)
}
#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn single_use_and_disconnect() {
        let broker = Broker::default();
        let task = Uuid::new_v4();
        let wait = Box::pin(broker.wait(task));
        let mut wait = wait;
        tokio::select! {biased;_=&mut wait=>panic!(),_=tokio::task::yield_now()=>()}
        let id = broker.status(task, "a")["challenge"]["challengeId"]
            .as_str()
            .unwrap()
            .parse()
            .unwrap();
        let reply = || Reply {
            boot_id: "a".into(),
            challenge_id: id,
            task_id: task,
            value: "fixture".into(),
        };
        assert!(broker.respond(reply(), "b").is_err());
        broker.respond(reply(), "a").unwrap();
        assert!(broker.respond(reply(), "a").is_err());
        assert!(wait.await.is_some());
        let mut wait = Box::pin(broker.wait(task));
        tokio::select! {biased;_=&mut wait=>panic!(),_=tokio::task::yield_now()=>()}
        drop(wait);
        assert!(broker.status(task, "a")["challenge"].is_null());
    }
    #[test]
    fn auth_needs_success_and_cookie() {
        let headers = [Field::new("Set-Cookie", "example=value; Secure")];
        let ok = br#"{"status":"ok"}"#;
        assert_eq!(
            session(200, ok, &headers).unwrap().as_str(),
            "example=value"
        );
        assert!(session(200, ok, &[]).is_none());
        assert!(session(403, ok, &headers).is_none());
        assert!(session(307, ok, &headers).is_none());
    }
}
