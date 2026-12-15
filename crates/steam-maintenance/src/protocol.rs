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

/// 旧布局只允许由缺省字段表示；不得把未知值、null 当成旧任务执行。
#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", try_from = "String")]
pub enum DirectoryLayout {
    #[default]
    #[serde(skip)]
    Legacy,
    Root,
}

impl TryFrom<String> for DirectoryLayout {
    type Error = &'static str;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        match value.as_str() {
            "root" => Ok(Self::Root),
            _ => Err("Steam 目录布局无效"),
        }
    }
}

impl DirectoryLayout {
    pub fn is_legacy(&self) -> bool {
        *self == Self::Legacy
    }

    pub fn install_dir(self) -> &'static Path {
        Path::new(match self {
            Self::Legacy => "/data/server",
            Self::Root => "/data",
        })
    }

    pub fn game_mount(self) -> &'static str {
        match self {
            Self::Legacy => "/data",
            Self::Root => "/data/server",
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RunRequest {
    pub task_id: Uuid,
    pub nonce: Uuid,
    pub account_id: Option<Uuid>,
    pub login_name: Option<String>,
    pub stage: Stage,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", tag = "stage", deny_unknown_fields)]
pub enum Stage {
    Probe,
    Login,
    VerifyLogin,
    /// 匿名读取应用元数据：不占安装目录，也不使用账号缓存。
    InspectAppInfo {
        #[serde(rename = "appId")]
        app_id: NonZeroU32,
    },
    Download {
        #[serde(rename = "appId")]
        app_id: NonZeroU32,
        validate: bool,
        // 旧部署插件无法过滤应用元数据，未显式请求时保留原命令。
        #[serde(default, rename = "prefetchAppInfo")]
        prefetch_app_info: bool,
        // 旧 helper 不认识该字段；未指定分支时不序列化，保持 0.2.8 的请求格式。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        branch: Option<String>,
        #[serde(
            default,
            rename = "directoryLayout",
            skip_serializing_if = "DirectoryLayout::is_legacy"
        )]
        directory_layout: DirectoryLayout,
    },
}

impl Stage {
    pub fn args(&self, target: Option<&Path>, login_name: Option<&str>) -> Option<Vec<String>> {
        if login_name.is_some_and(|login| !is_login_name(login)) {
            return None;
        }
        if let Stage::Download {
            branch: Some(branch),
            ..
        } = self
            && !is_valid_branch(branch)
        {
            return None;
        }
        let mut args = vec!["+@ShutdownOnFailedCommand".into(), "1".into()];
        if *self != Stage::Login {
            args.extend(["+@NoPromptForPassword".into(), "1".into()]);
        }
        match self {
            Stage::Probe => (),
            Stage::InspectAppInfo { app_id } => {
                // 不设安装目录；连续两次打印，规避 SteamCMD 非交互冷缓存首次返回空对象。
                args.extend([
                    "+login".into(),
                    "anonymous".into(),
                    "+app_info_update".into(),
                    "1".into(),
                    "+app_info_print".into(),
                    app_id.to_string(),
                    "+app_info_print".into(),
                    app_id.to_string(),
                ]);
            }
            Stage::Login | Stage::VerifyLogin | Stage::Download { .. } => {
                let target = target?;
                let text = target.to_str()?;
                if !target.is_absolute() || text.contains('"') || text.chars().any(char::is_control)
                {
                    return None;
                }
                let login = match self {
                    Stage::Download { .. } => login_name.unwrap_or("anonymous"),
                    _ => login_name?,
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
                    branch,
                    ..
                } = self
                {
                    // 私有缓存为空时仅更新索引仍可能缺少配置，安装前显式读取目标应用。
                    if *prefetch_app_info {
                        args.extend([
                            "+app_info_update".into(),
                            "1".into(),
                            "+app_info_print".into(),
                            app_id.to_string(),
                        ]);
                    }
                    args.extend(["+app_update".into(), app_id.to_string()]);
                    if let Some(branch) = branch {
                        // 显式 public 同样传 -beta；分支名已校验，不会成为 SteamCMD 开关。
                        args.extend(["-beta".into(), branch.clone()]);
                    }
                    if *validate {
                        args.push("validate".into());
                    }
                }
            }
        }
        args.push("+quit".into());
        Some(args)
    }
}

/// 只拦截会被 SteamCMD 当作开关或命令的字符，不维护分支白名单。
pub fn is_valid_branch(name: &str) -> bool {
    (1..=64).contains(&name.len())
        && !name.starts_with('-')
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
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
            && match &self.stage {
                Stage::Probe | Stage::InspectAppInfo { .. } => anonymous,
                Stage::Login | Stage::VerifyLogin => account_valid,
                Stage::Download { branch, .. } => {
                    (account_valid || anonymous) && branch.as_deref().is_none_or(is_valid_branch)
                }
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub minecraft: Option<MinecraftCheck>,
}

/// 仅在 Minecraft 维护时发送；来自节点部署记录，不接受来自浏览器的启动命令。
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct MinecraftCheck {
    pub mode: String,
    pub program: String,
    pub args: Vec<String>,
    pub environment_id: Option<Uuid>,
    pub engine_id: Option<String>,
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
    fn steam_layout_is_explicit_and_legacy_wire_is_unchanged() {
        use serde_json::json;
        let mut wire =
            json!({"stage":"download","appId":896660,"validate":true,"prefetchAppInfo":true});
        for (layout, install, mount) in [
            (DirectoryLayout::Legacy, "/data/server", "/data"),
            (DirectoryLayout::Root, "/data", "/data/server"),
        ] {
            if !layout.is_legacy() {
                wire["directoryLayout"] = json!("root");
            }
            let stage = serde_json::from_value::<Stage>(wire.clone()).unwrap();
            assert_eq!(json!(stage), wire);
            assert_eq!(layout.install_dir(), Path::new(install));
            assert_eq!(layout.game_mount(), mount);
        }
        for invalid in [
            json!(null),
            json!("legacy"),
            json!(""),
            json!({"root":null}),
            json!(true),
        ] {
            wire["directoryLayout"] = invalid;
            assert!(serde_json::from_value::<Stage>(wire.clone()).is_err());
        }
    }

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

    fn request(stage: Stage) -> RunRequest {
        RunRequest {
            task_id: Uuid::new_v4(),
            nonce: Uuid::new_v4(),
            account_id: None,
            login_name: None,
            stage,
        }
    }

    fn inspect(app_id: u32) -> Stage {
        Stage::InspectAppInfo {
            app_id: NonZeroU32::new(app_id).unwrap(),
        }
    }

    #[test]
    fn branch_names_reject_switches_commands_and_oversize_values() {
        for valid in [
            "public",
            "beta",
            "a",
            "previous",
            "1.2_build-3",
            &"b".repeat(64),
        ] {
            assert!(is_valid_branch(valid), "{valid:?}");
        }
        for invalid in [
            "",
            &"c".repeat(65),
            "-beta",
            "--",
            "-betapassword",
            "+quit",
            "beta branch",
            "beta\n",
            "beta\"x",
            "beta/..",
            "beta;x",
            "beta&x",
            "分支",
        ] {
            assert!(!is_valid_branch(invalid), "{invalid:?}");
        }
    }

    #[test]
    fn app_info_inspection_is_anonymous_and_needs_no_directory() {
        assert_eq!(
            serde_json::to_value(inspect(896660)).unwrap(),
            serde_json::json!({"stage":"inspectAppInfo","appId":896660})
        );
        assert_eq!(
            serde_json::to_value(Stage::Probe).unwrap(),
            serde_json::json!({"stage":"probe"})
        );
        assert!(request(inspect(896660)).validate());
        for (account, login) in [(Some(Uuid::new_v4()), None), (None, Some("fixture".into()))] {
            let mut denied = request(inspect(896660));
            denied.account_id = account;
            denied.login_name = login;
            assert!(!denied.validate());
        }
        for target in [None, Some(Path::new("/data/server"))] {
            assert_eq!(
                inspect(896660).args(target, None).unwrap(),
                [
                    "+@ShutdownOnFailedCommand",
                    "1",
                    "+@NoPromptForPassword",
                    "1",
                    "+login",
                    "anonymous",
                    "+app_info_update",
                    "1",
                    "+app_info_print",
                    "896660",
                    "+app_info_print",
                    "896660",
                    "+quit",
                ]
            );
        }
        assert!(inspect(896660).args(None, Some("name +quit")).is_none());
    }

    #[test]
    fn download_branch_is_omitted_by_default_and_precedes_validation_when_set() {
        let target = if cfg!(windows) {
            r"C:\Game Servers\server"
        } else {
            "/data/server"
        };
        let build = |branch: Option<&str>, validate| {
            let mut wire =
                serde_json::json!({"stage":"download","appId":232250,"validate":validate});
            if let Some(branch) = branch {
                wire["branch"] = branch.into();
            }
            serde_json::from_value::<Stage>(wire).unwrap()
        };
        // 未指定分支时序列化不含 branch 字段，旧 helper 0.2.8 仍能解析同一请求。
        let plain = build(None, true);
        assert_eq!(
            serde_json::to_value(&plain).unwrap(),
            serde_json::json!({"stage":"download","appId":232250,"validate":true,"prefetchAppInfo":false})
        );
        for validate in [false, true] {
            let stage = build(Some("public"), validate);
            let mut wire = serde_json::to_value(&stage).unwrap();
            assert_eq!(wire["branch"], "public");
            wire["prefetchAppInfo"] = true.into();
            let stage: Stage = serde_json::from_value(wire).unwrap();
            assert!(request(stage.clone()).validate());
            let args = stage.args(Some(Path::new(target)), None).unwrap();
            let update = args.iter().position(|arg| arg == "+app_update").unwrap();
            assert_eq!(args[update + 1], "232250");
            let mut tail = vec!["-beta", "public"];
            if validate {
                tail.push("validate");
            }
            tail.push("+quit");
            assert_eq!(&args[update + 2..], &tail[..]);
        }
        for invalid in ["-betapassword", "+quit", "a b", "", "分支"] {
            let stage = build(Some(invalid), true);
            assert!(!request(stage.clone()).validate(), "{invalid:?}");
            assert!(
                stage.args(Some(Path::new(target)), None).is_none(),
                "{invalid:?}"
            );
        }
        assert!(build(None, true).args(None, None).is_none());
    }
}
