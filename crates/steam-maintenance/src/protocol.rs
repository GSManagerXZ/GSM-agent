//! 仅供受信 Worker 的部署桥接，不是节点网络 API。
use serde::{Deserialize, Serialize};
use std::{num::NonZeroU32, path::Path};
use uuid::Uuid;

pub const DOCKER: &str = "process.docker";
pub const NATIVE: &str = "process.native";
pub const HELPER: &str = "steam.deployment.helper";
pub const MAINTENANCE: &str = "steam.deployment.maintenance";
pub const VERSION: u32 = 1;
pub const HELPER_OPERATIONS: &[&str] = &[
    "preflight",
    "run",
    "reconcile",
    "accountIdle",
    "taskReconcile",
];
pub const MAINTENANCE_OPERATIONS: &[&str] = &["check"];

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RunRequest {
    pub task_id: Uuid,
    pub nonce: Uuid,
    pub account_id: Option<Uuid>,
    pub login_name: Option<String>,
    pub stage: Stage,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", tag = "stage", deny_unknown_fields)]
pub enum Stage {
    Probe,
    Login,
    VerifyLogin,
    Download {
        #[serde(rename = "appId")]
        app_id: NonZeroU32,
        validate: bool,
        // 旧部署插件无法过滤应用元数据，未显式请求时保留原命令。
        #[serde(default, rename = "prefetchAppInfo")]
        prefetch_app_info: bool,
    },
}

impl Stage {
    pub fn args(self, target: Option<&Path>, account: Option<&str>) -> Option<Vec<String>> {
        if account.is_some_and(|login| !is_login_name(login)) {
            return None;
        }
        let mut args = vec!["+@ShutdownOnFailedCommand".into(), "1".into()];
        if self != Stage::Login {
            args.extend(["+@NoPromptForPassword".into(), "1".into()]);
        }
        if self != Stage::Probe {
            let target = target?;
            let text = target.to_str()?;
            if !target.is_absolute() || text.contains('"') || text.chars().any(char::is_control) {
                return None;
            }
            let login = match self {
                Stage::Download { .. } => account.unwrap_or("anonymous"),
                _ => account?,
            };
            args.extend([
                "+force_install_dir".into(),
                text.into(),
                "+login".into(),
                login.into(),
            ]);
            if let Stage::Download {
                app_id,
                validate,
                prefetch_app_info,
            } = self
            {
                // 私有缓存为空时仅更新索引仍可能缺少配置，安装前显式读取目标应用。
                if prefetch_app_info {
                    args.extend([
                        "+app_info_update".into(),
                        "1".into(),
                        "+app_info_print".into(),
                        app_id.to_string(),
                    ]);
                }
                args.extend(["+app_update".into(), app_id.to_string()]);
                if validate {
                    args.push("validate".into());
                }
            }
        }
        args.push("+quit".into());
        Some(args)
    }
}

pub fn is_login_name(input: &str) -> bool {
    (1..=64).contains(&input.len())
        && !input.eq_ignore_ascii_case("anonymous")
        && input
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
}

impl RunRequest {
    pub fn validate(&self) -> bool {
        let account_valid = self.account_id.is_some_and(|id| !id.is_nil())
            && self.login_name.as_deref().is_some_and(is_login_name);
        let anonymous = self.account_id.is_none() && self.login_name.is_none();
        !self.task_id.is_nil()
            && !self.nonce.is_nil()
            && match self.stage {
                Stage::Probe => anonymous,
                Stage::Login | Stage::VerifyLogin => account_valid,
                Stage::Download { .. } => account_valid || anonymous,
            }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CheckRequest {
    pub task_id: Uuid,
    /// 需要在这一提供方找到的原实例；其他提供方只检查重叠。
    pub instance_id: Option<Uuid>,
    /// Panel 在取得停止实例快照时看到的配置版本。
    pub revision: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", tag = "type", deny_unknown_fields)]
pub enum HelperEvent {
    Started,
    InputAccepted,
    Exited { code: i32 },
    Cleaned,
    Conflict,
}

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", tag = "type", deny_unknown_fields)]
pub enum HelperControl {
    Cancel,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn helper_download_prefetch_is_opt_in_and_precedes_update_for_both_logins() {
        let target = if cfg!(windows) {
            r"C:\Game Servers\server"
        } else {
            "/data/server"
        };
        for login in [None, Some("Account_2")] {
            for validate in [false, true] {
                let mut wire = serde_json::json!({
                    "stage":"download", "appId":2394010, "validate":validate
                });
                for prefetch in [false, true] {
                    if prefetch {
                        wire["prefetchAppInfo"] = true.into();
                    }
                    let stage: Stage = serde_json::from_value(wire.clone()).unwrap();
                    let mut expected = vec![
                        "+@ShutdownOnFailedCommand",
                        "1",
                        "+@NoPromptForPassword",
                        "1",
                        "+force_install_dir",
                        target,
                        "+login",
                        login.unwrap_or("anonymous"),
                    ];
                    if prefetch {
                        expected.extend(["+app_info_update", "1", "+app_info_print", "2394010"]);
                    }
                    expected.extend(["+app_update", "2394010"]);
                    if validate {
                        expected.push("validate");
                    }
                    expected.push("+quit");
                    assert_eq!(
                        stage.args(Some(Path::new(target)), login).unwrap(),
                        expected
                    );
                }
            }
        }
    }

    #[test]
    fn auth_and_cache_check_set_private_directory_before_login_without_downloading() {
        assert_eq!(
            Stage::Probe.args(None, None).unwrap(),
            [
                "+@ShutdownOnFailedCommand",
                "1",
                "+@NoPromptForPassword",
                "1",
                "+quit"
            ]
        );
        let target = if cfg!(windows) {
            r"C:\Steam Private\account"
        } else {
            "/var/lib/gsm-steam"
        };
        let account = Some("fixture_account");
        for stage in [Stage::Login, Stage::VerifyLogin] {
            let args = stage.args(Some(Path::new(target)), account).unwrap();
            let start = if stage == Stage::Login { 2 } else { 4 };
            assert_eq!(
                &args[start..],
                &[
                    "+force_install_dir",
                    target,
                    "+login",
                    "fixture_account",
                    "+quit"
                ]
            );
            assert!(stage.args(None, account).is_none());
            assert!(stage.args(Some(Path::new(target)), None).is_none());
        }
    }
}
