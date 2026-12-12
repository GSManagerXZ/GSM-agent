use std::{
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use serde::Serialize;
use tokio::sync::oneshot;
use uuid::Uuid;
use zeroize::Zeroizing;

const CHALLENGE_TTL: Duration = Duration::from_secs(120);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum Kind {
    Password,
    EmailCode,
    GuardCode,
    DeviceApproval,
}

impl Kind {
    fn accepts_secret(self) -> bool {
        self != Self::DeviceApproval
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Rejected {
    Busy,
    NotCurrent,
    Expired,
    NoInputExpected,
    InvalidSecret,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Status {
    account_id: Uuid,
    challenge: Option<Prompt>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
struct Prompt {
    id: Uuid,
    kind: Kind,
    expires_in_ms: u64,
}

pub(crate) type Secret = Zeroizing<String>;

struct Waiting {
    id: Uuid,
    kind: Kind,
    expires: Instant,
    response: Option<oneshot::Sender<Secret>>,
}

struct Active {
    task_id: String,
    account_id: Uuid,
    waiting: Option<Waiting>,
}

#[derive(Clone, Default)]
pub(crate) struct Broker(Arc<Mutex<Option<Active>>>);

pub(crate) struct Session {
    broker: Broker,
    task_id: String,
}

impl Broker {
    pub(crate) fn begin(&self, task_id: &str, account_id: Uuid) -> Result<Session, Rejected> {
        let mut active = self.0.lock().unwrap();
        if active.is_some() {
            return Err(Rejected::Busy);
        }
        *active = Some(Active {
            task_id: task_id.into(),
            account_id,
            waiting: None,
        });
        Ok(Session {
            broker: self.clone(),
            task_id: task_id.into(),
        })
    }

    pub(crate) fn status(&self, task_id: &str) -> Option<Status> {
        let active = self.0.lock().unwrap();
        let active = active.as_ref().filter(|active| active.task_id == task_id)?;
        Some(Status {
            account_id: active.account_id,
            challenge: active.waiting.as_ref().and_then(|waiting| {
                let remaining = waiting.expires.checked_duration_since(Instant::now())?;
                Some(Prompt {
                    id: waiting.id,
                    kind: waiting.kind,
                    expires_in_ms: remaining.as_millis() as u64,
                })
            }),
        })
    }

    pub(crate) fn respond(
        &self,
        task_id: &str,
        account_id: Uuid,
        challenge: Uuid,
        value: Secret,
    ) -> Result<(), Rejected> {
        if value.is_empty() || value.len() > 1024 || value.chars().any(char::is_control) {
            return Err(Rejected::InvalidSecret);
        }
        let sender = {
            let mut guard = self.0.lock().unwrap();
            let active = guard
                .as_mut()
                .filter(|active| active.task_id == task_id && active.account_id == account_id)
                .ok_or(Rejected::NotCurrent)?;
            let waiting = active
                .waiting
                .as_ref()
                .filter(|waiting| waiting.id == challenge)
                .ok_or(Rejected::NotCurrent)?;
            if waiting.expires <= Instant::now() {
                active.waiting = None;
                return Err(Rejected::Expired);
            }
            if !waiting.kind.accepts_secret() {
                return Err(Rejected::NoInputExpected);
            }
            active
                .waiting
                .take()
                .and_then(|waiting| waiting.response)
                .ok_or(Rejected::NotCurrent)?
        };
        sender.send(value).map_err(|_| Rejected::NotCurrent)
    }
}

impl Session {
    pub(crate) fn deadline(&self) -> Option<tokio::time::Instant> {
        let guard = self.broker.0.lock().unwrap();
        let active = guard
            .as_ref()
            .filter(|active| active.task_id == self.task_id)?;
        active
            .waiting
            .as_ref()
            .map(|waiting| waiting.expires.into())
    }

    pub(crate) fn prompt(&self, kind: Kind) -> Result<Option<oneshot::Receiver<Secret>>, Rejected> {
        let mut guard = self.broker.0.lock().unwrap();
        let active = guard
            .as_mut()
            .filter(|active| active.task_id == self.task_id)
            .ok_or(Rejected::NotCurrent)?;
        if active
            .waiting
            .as_ref()
            .is_some_and(|waiting| waiting.expires > Instant::now())
        {
            return Err(Rejected::Busy);
        }
        let (response, receive) = if kind.accepts_secret() {
            let (sender, receiver) = oneshot::channel();
            (Some(sender), Some(receiver))
        } else {
            (None, None)
        };
        active.waiting = Some(Waiting {
            id: Uuid::new_v4(),
            kind,
            expires: Instant::now() + CHALLENGE_TTL,
            response,
        });
        Ok(receive)
    }

    pub(crate) fn clear_prompt(&self) {
        let mut guard = self.broker.0.lock().unwrap();
        if let Some(active) = guard
            .as_mut()
            .filter(|active| active.task_id == self.task_id)
        {
            active.waiting = None;
        }
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        let mut guard = self.broker.0.lock().unwrap();
        if guard
            .as_ref()
            .is_some_and(|active| active.task_id == self.task_id)
        {
            *guard = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn simultaneous_replies_can_feed_only_one_secret() {
        let broker = Broker::default();
        let account = Uuid::new_v4();
        let session = broker.begin("task", account).unwrap();
        let accepted = session.prompt(Kind::Password).unwrap().unwrap();
        let id = broker.status("task").unwrap().challenge.unwrap().id;
        let barrier = Arc::new(tokio::sync::Barrier::new(2));
        let start = |value: &'static str| {
            let broker = broker.clone();
            let barrier = barrier.clone();
            tokio::spawn(async move {
                barrier.wait().await;
                broker.respond("task", account, id, Secret::new(value.into()))
            })
        };
        let first = start("value1");
        let second = start("value2");
        let results = [first.await.unwrap(), second.await.unwrap()];
        assert_eq!(results.iter().filter(|result| result.is_ok()).count(), 1);
        assert!(matches!(
            accepted.await.unwrap().as_str(),
            "value1" | "value2"
        ));
        assert!(broker.status("task").unwrap().challenge.is_none());
    }

    #[tokio::test]
    async fn new_challenge_after_approval_never_accepts_an_old_id_or_control_bytes() {
        let broker = Broker::default();
        let account = Uuid::new_v4();
        let session = broker.begin("task", account).unwrap();
        assert!(session.prompt(Kind::DeviceApproval).unwrap().is_none());
        assert!(session.deadline().is_some());
        let old = broker.status("task").unwrap().challenge.unwrap().id;
        let respond = |task, account, id, value: &str| {
            broker.respond(task, account, id, Secret::new(value.to_owned()))
        };
        assert_eq!(
            respond("task", account, old, "yes"),
            Err(Rejected::NoInputExpected)
        );
        session.clear_prompt();
        assert!(session.deadline().is_none());
        let next = session.prompt(Kind::GuardCode).unwrap().unwrap();
        let id = broker.status("task").unwrap().challenge.unwrap().id;
        assert_ne!(id, old);
        assert_eq!(
            respond("task", account, old, "123"),
            Err(Rejected::NotCurrent)
        );
        assert_eq!(
            respond("task", Uuid::new_v4(), id, "123"),
            Err(Rejected::NotCurrent)
        );
        assert_eq!(
            respond("different", account, id, "123"),
            Err(Rejected::NotCurrent)
        );
        assert_eq!(
            respond("task", account, id, "1\n2"),
            Err(Rejected::InvalidSecret)
        );
        assert_eq!(respond("task", account, id, "123"), Ok(()));
        assert_eq!(next.await.unwrap().as_str(), "123");
        let _next = session.prompt(Kind::EmailCode).unwrap().unwrap();
        let expiring = broker.status("task").unwrap().challenge.unwrap().id;
        broker
            .0
            .lock()
            .unwrap()
            .as_mut()
            .unwrap()
            .waiting
            .as_mut()
            .unwrap()
            .expires = Instant::now();
        assert_eq!(
            respond("task", account, expiring, "123"),
            Err(Rejected::Expired)
        );
        drop(session);
        assert!(broker.status("task").is_none());
    }
}
