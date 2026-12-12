use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use uuid::Uuid;

use crate::steamcmd::login_name;

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct Account {
    pub(crate) account_id: Uuid,
    pub(crate) login_name: String,
    pub(crate) authenticated_at_ms: i64,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", tag = "mode", deny_unknown_fields)]
pub(crate) enum LoginChoice {
    Current,
    Anonymous,
    Account {
        #[serde(rename = "accountId")]
        account_id: Uuid,
    },
}

impl Default for LoginChoice {
    fn default() -> Self {
        Self::Current
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", tag = "mode", deny_unknown_fields)]
pub(crate) enum BoundLogin {
    Anonymous,
    Account {
        #[serde(rename = "accountId")]
        account_id: Uuid,
    },
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct Accounts {
    active_account_id: Option<Uuid>,
    accounts: BTreeMap<Uuid, Account>,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Rejected {
    Invalid,
    Missing,
    Conflict,
}

impl Accounts {
    pub(crate) fn active(&self) -> Option<Uuid> {
        self.active_account_id
    }

    pub(crate) fn values(&self) -> impl Iterator<Item = &Account> {
        self.accounts.values()
    }

    pub(crate) fn get(&self, id: Uuid) -> Option<&Account> {
        self.accounts.get(&id)
    }

    pub(crate) fn select(&mut self, account_id: Uuid) -> Result<(), Rejected> {
        self.get(account_id).ok_or(Rejected::Missing)?;
        self.active_account_id = Some(account_id);
        Ok(())
    }

    pub(crate) fn bind(&self, choice: LoginChoice) -> Result<BoundLogin, Rejected> {
        let resolved = match choice {
            LoginChoice::Anonymous => None,
            LoginChoice::Current => self.active_account_id,
            LoginChoice::Account { account_id } => Some(account_id),
        };
        match resolved {
            Some(account_id) => {
                self.get(account_id).ok_or(Rejected::Missing)?;
                Ok(BoundLogin::Account { account_id })
            }
            None => Ok(BoundLogin::Anonymous),
        }
    }

    pub(crate) fn identify_login(
        &self,
        login: &str,
        account_id: Option<Uuid>,
    ) -> Result<Uuid, Rejected> {
        if !login_name(login) {
            return Err(Rejected::Invalid);
        }
        let existing = self
            .values()
            .find(|account| account.login_name.eq_ignore_ascii_case(login));
        match (existing, account_id) {
            (Some(account), Some(id)) if account.account_id == id => Ok(id),
            (Some(_), _) => Err(Rejected::Conflict),
            (None, Some(_)) => Err(Rejected::Missing),
            (None, None) => Ok(Uuid::new_v4()),
        }
    }

    /// 调用方核对新进程无需秘密即可复用缓存后，才提交账号变更。
    pub(crate) fn authenticated(&mut self, account: Account) -> Result<(), Rejected> {
        if !login_name(&account.login_name) || account.account_id.is_nil() {
            return Err(Rejected::Invalid);
        }
        let id = account.account_id;
        if self.values().any(|other| {
            other.login_name.eq_ignore_ascii_case(&account.login_name) != (other.account_id == id)
        }) {
            return Err(Rejected::Conflict);
        }
        self.accounts.insert(id, account);
        if self.active_account_id.is_none() {
            self.active_account_id = Some(id);
        }
        Ok(())
    }

    // 先执行所属缓存的可靠清理，成功后才调用。
    pub(crate) fn forget(&mut self, account_id: Uuid) -> Result<(), Rejected> {
        self.accounts.remove(&account_id).ok_or(Rejected::Missing)?;
        if self.active_account_id == Some(account_id) {
            self.active_account_id = None;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_first_login_is_reused_by_default_and_existing_jobs_keep_their_binding() {
        let mut accounts = Accounts::default();
        assert_eq!(
            accounts.bind(LoginChoice::default()),
            Ok(BoundLogin::Anonymous)
        );
        let first = accounts.identify_login("steam_user", None).unwrap();
        accounts
            .authenticated(Account {
                account_id: first,
                login_name: "steam_user".into(),
                authenticated_at_ms: 1,
            })
            .unwrap();
        let bound = accounts.bind(LoginChoice::default()).unwrap();
        assert_eq!(bound, BoundLogin::Account { account_id: first });
        assert_eq!(
            accounts.bind(LoginChoice::Anonymous),
            Ok(BoundLogin::Anonymous)
        );
        let other = accounts.identify_login("steam_second", None).unwrap();
        accounts
            .authenticated(Account {
                account_id: other,
                login_name: "steam_second".into(),
                authenticated_at_ms: 2,
            })
            .unwrap();
        assert_eq!(accounts.active(), Some(first));
        accounts.select(other).unwrap();
        assert_eq!(
            accounts.bind(LoginChoice::default()),
            Ok(BoundLogin::Account { account_id: other })
        );
        assert_eq!(bound, BoundLogin::Account { account_id: first });
        accounts.forget(first).unwrap();
        assert_eq!(
            accounts.bind(LoginChoice::Account { account_id: first }),
            Err(Rejected::Missing)
        );
        assert_eq!(accounts.active(), Some(other));
    }

    #[test]
    fn account_rename_or_reauthentication_cannot_cross_account_cache_ids() {
        let mut accounts = Accounts::default();
        let id = accounts.identify_login("Steam_user", None).unwrap();
        accounts
            .authenticated(Account {
                account_id: id,
                login_name: "Steam_user".into(),
                authenticated_at_ms: 1,
            })
            .unwrap();
        assert_eq!(
            accounts.identify_login("steam_user", None),
            Err(Rejected::Conflict)
        );
        assert_eq!(accounts.identify_login("STEAM_USER", Some(id)), Ok(id));
        assert_eq!(
            accounts.identify_login("other", Some(id)),
            Err(Rejected::Missing)
        );
        assert_eq!(
            accounts.identify_login("anonymous", None),
            Err(Rejected::Invalid)
        );
    }
}
