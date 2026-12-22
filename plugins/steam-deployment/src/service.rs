use crate::{
    accounts::{Account, BoundLogin, LoginChoice},
    challenge::Broker,
    config::{Config, Environment, Runtime, Snapshot},
    drive::{self, AuthMode, AuthReceipt, Run, error},
    host,
    launch::TransientDisposition,
    steamcmd::{self, Action},
    storage::{AccountLease, DeploymentReceipt, Storage},
    vdf::{self, AppBranchesParser},
};
use gsm_file_access::{DirectoryProof, clear_host_directory, host_directory_proof};
#[cfg(target_os = "linux")]
use gsm_plugin_sdk::TaskState;
use gsm_plugin_sdk::{BridgeCapability, BridgeMessage, CallCode, CallError, TaskContext};
use gsm_steam_maintenance::{
    Lease, Scope, Store,
    protocol::{self, CheckRequest, DirectoryLayout, RunRequest, Stage},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    io::Read,
    num::NonZeroU32,
    path::{Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use uuid::Uuid;

pub(crate) type Result<T> = std::result::Result<T, CallError>;

/// 读取安装清单的上限；正常的 `appmanifest` 远小于此值。
const MANIFEST_LIMIT: u64 = 1024 * 1024;
/// Linux 分支查询预检的单步上限；同时受 90 秒总预算剩余时间约束。
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
const BRANCHES_PREFLIGHT_LIMIT: Duration = Duration::from_secs(15);

pub(crate) struct Service {
    pub(crate) storage: Storage,
    pub(crate) broker: Broker,
    state: PathBuf,
    config: gsm_plugin_sdk::PluginConfig<Config>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct AuthRequest {
    pub(crate) environment: Environment,
    pub(crate) login_name: String,
    pub(crate) account_id: Option<Uuid>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct BranchQuery {
    pub(crate) app_id: String,
    #[serde(default)]
    pub(crate) environment: Environment,
}

impl BranchQuery {
    pub(crate) fn app_id(&self) -> Result<NonZeroU32> {
        steamcmd::app_id(&self.app_id).ok_or_else(|| CallError::invalid("Steam AppID 无效"))
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct Game {
    pub(crate) action: Action,
    pub(crate) app_id: String,
    pub(crate) directory: PathBuf,
    #[serde(default, skip_serializing_if = "DirectoryLayout::is_legacy")]
    pub(crate) directory_layout: DirectoryLayout,
    pub(crate) instance_id: Option<Uuid>,
    pub(crate) revision: Option<String>,
    #[serde(default)]
    pub(crate) confirm_reinstall: bool,
    /// 指定 Steam 分支；省略时不序列化到 helper 请求，保持与旧版的兼容。
    #[serde(default)]
    pub(crate) branch: Option<String>,
}

impl Game {
    pub(crate) fn validate_for(&self, runtime: Runtime) -> Result<()> {
        if !runtime.docker() && !self.directory_layout.is_legacy() {
            return Err(CallError::invalid(
                "仅 Linux Docker 部署可指定 Steam 根目录布局",
            ));
        }
        self.validate()
    }

    pub(crate) fn validate(&self) -> Result<()> {
        let create = self.action == Action::Install;
        let instance = self.instance_id.is_some_and(|id| !id.is_nil());
        let revision = self.revision.as_deref().is_some_and(|value| {
            value
                .parse::<u64>()
                .is_ok_and(|revision| revision != 0 && revision.to_string() == value)
        });
        let branch = self.branch.as_deref().is_none_or(protocol::is_valid_branch);
        if !self.directory.is_absolute()
            || steamcmd::app_id(&self.app_id).is_none()
            || !branch
            || (create && (self.instance_id.is_some() || self.revision.is_some()))
            || (!create && (!instance || !revision))
            || self.confirm_reinstall != (self.action == Action::Reinstall)
        {
            return Err(CallError::invalid(
                "Steam AppID、分支、绝对路径、实例版本与部署动作不匹配",
            ));
        }
        Ok(())
    }

    fn maintenance_ownership(
        &self,
        stored: Option<&DeploymentReceipt>,
        proof: &DirectoryProof,
        runtime: Runtime,
    ) -> Result<bool> {
        let expected = stored
            .filter(|record| record.app_id == self.app_id && record.proof == *proof)
            .ok_or_else(|| unavailable("部署目录的来源、AppID 或原对象身份无法确认，未执行维护"))?;
        if expected.runtime != runtime {
            return Err(unavailable(
                "[STEAM_RUNTIME_MISMATCH] 运行方式与原 Steam 部署记录不符；未清理或写入，请按原实例的运行方式维护",
            ));
        }
        if expected.directory_layout != self.directory_layout {
            return Err(unavailable(
                "[STEAM_LAYOUT_MISMATCH] 请求布局与原 Steam 部署记录不符；未清理或写入，请核对面板版本和原实例",
            ));
        }
        Ok(expected.owns_all)
    }
}

impl Service {
    pub(crate) fn open(
        state: PathBuf,
        config: gsm_plugin_sdk::PluginConfig<Config>,
    ) -> anyhow::Result<Self> {
        let state = state.canonicalize()?;
        Ok(Self {
            storage: Storage::open(&state)?,
            broker: Broker::default(),
            config,
            state,
        })
    }

    pub(crate) async fn preflight(
        &self,
        environment: Environment,
        context: &TaskContext,
    ) -> Result<Value> {
        let snapshot = Snapshot::new(&self.config, environment, &self.storage)?;
        let mut report = snapshot.settings.report();
        #[cfg(target_os = "linux")]
        if snapshot.runtime().docker() {
            let image = crate::linux::preflight(&context.bridge)
                .await
                .map_err(unavailable)?;
            require_app_info(&image)?;
            report["image"] = json!(image.get("image"));
            report["imageId"] = json!(image.get("imageId"));
            for field in ["inspectAppInfo", "betaBranch", "rootLayout"] {
                report[field] = json!(supports(&image, field));
            }
            if snapshot.require_helper(&image).is_err() {
                report["steamcmdProblem"] = json!("selfUpdateUnsupported");
            } else {
                report["ready"] = json!(report["imageId"].is_string());
            }
        }
        if !snapshot.runtime().docker() {
            let _ = context;
            report["inspectAppInfo"] = json!(true);
            report["betaBranch"] = json!(true);
            report["rootLayout"] = json!(false);
            report["steamcmdManaged"] = json!(snapshot.managed);
            if host::missing(snapshot.settings.steamcmd_directory.as_deref()) {
                report["steamcmdProblem"] = json!("directoryMissing");
            } else if let Some(path) = snapshot
                .settings
                .steamcmd_directory
                .as_deref()
                .filter(|p| !p.as_os_str().is_empty())
            {
                let disabled = snapshot.settings.disable_steamcmd_self_update;
                match host::Tool::locate(path, disabled) {
                    Ok(tool) => {
                        let ready = self
                            .storage
                            .probe_matches(
                                &tool.probe_key().map_err(unavailable)?,
                                snapshot.managed,
                            )
                            .map_err(unavailable)?;
                        report["ready"] = json!(ready);
                        report["probeRequired"] = json!(!ready);
                    }
                    Err(e) => {
                        report["steamcmdProblem"] = json!(if e.is::<host::NotInitialized>() {
                            "notInitialized"
                        } else {
                            "directoryInvalid"
                        })
                    }
                }
            }
        }
        Ok(report)
    }

    /// 只读查询公开分支：不占目录、不绑定账号，从入口统一受 90 秒总预算约束。
    pub(crate) async fn run_branches(
        &self,
        query: BranchQuery,
        context: &TaskContext,
    ) -> Result<Value> {
        let task = task_id(context)?;
        let app_id = query.app_id()?;
        let environment = Snapshot::new(&self.config, query.environment, &self.storage)?;
        // 预检、准备、启动、读取与停机确认共用这一个总预算，各阶段只使用其中的剩余时间。
        let budget = drive::BranchBudget::for_branches(tokio::time::Instant::now());
        drive::phase(context, "listingBranches").await;
        if context.is_cancellation_requested() {
            return Err(context.complete_cancelled());
        }
        #[cfg(target_os = "linux")]
        if environment.runtime().docker() {
            let image = run_branch_preflight(
                crate::linux::preflight(&context.bridge),
                context.cancelled(),
                || context.complete_cancelled(),
                budget.run_deadline(),
            )
            .await?;
            require_app_info_inspect(&image)?;
            environment.require_helper(&image)?;
            if image.get("imageId").and_then(Value::as_str).is_none() {
                return Err(unavailable(
                    "[STEAM_IMAGE_MISSING] 本节点未找到所需的 Steam 镜像；请手动拉取后重新检查",
                ));
            }
        }
        // 临时目录名由任务确定：首次停机未确认而保留后，`operation.reconcile` 能据此精确清理。
        let nonce = branch_transient_nonce(task);
        with_transient_nonce(&self.storage, nonce, |work_dir| async move {
            self.inspect_branches(
                app_id,
                task,
                nonce,
                &environment,
                &work_dir,
                context,
                budget,
            )
            .await
        })
        .await
    }

    /// 运行一次匿名的应用元数据检查；不占目录租约，也不核对实例提供方。
    #[allow(clippy::too_many_arguments)]
    async fn inspect_branches(
        &self,
        app_id: NonZeroU32,
        task: Uuid,
        nonce: Uuid,
        environment: &Snapshot,
        work_dir: &Path,
        context: &TaskContext,
        budget: drive::BranchBudget,
    ) -> (Result<Value>, TransientDisposition) {
        let mut parser = AppBranchesParser::new(app_id);
        let request = RunRequest {
            task_id: task,
            disable_steamcmd_self_update: environment.settings.disable_steamcmd_self_update,
            nonce,
            account_id: None,
            login_name: None,
            stage: Stage::InspectAppInfo { app_id },
        };
        let mut run = match self
            .start_branch_inspect(context, environment, request, work_dir, budget)
            .await
        {
            (Ok(run), _) => run,
            (Err(failure), disposition) => return (Err(failure), disposition),
        };
        if let Err(failure) =
            drive::inspect_app_info(&mut run, app_id, &mut parser, context, budget).await
        {
            return (Err(failure), TransientDisposition::ClearNow);
        }
        let branches = match parser.finish() {
            Ok(branches) => branches,
            Err(overflow) => {
                return (
                    Err(error(
                        CallCode::Unavailable,
                        format!("[STEAM_BRANCH_LIST_OVERFLOW] {overflow}"),
                    )),
                    TransientDisposition::ClearNow,
                );
            }
        };
        if branches.is_empty() {
            return (
                Ok(
                    json!({"appId":app_id.to_string(),"available":false,"reason":"anonymousAppInfoDenied","branches":[]}),
                ),
                TransientDisposition::ClearNow,
            );
        }
        let public_build_id = branches
            .iter()
            .find(|branch| branch.name == "public")
            .map_or("", |branch| branch.build_id.as_str());
        (
            Ok(
                json!({"appId":app_id.to_string(),"available":true,"publicBuildId":public_build_id,"branches":branches}),
            ),
            TransientDisposition::ClearNow,
        )
    }

    async fn start_branch_inspect(
        &self,
        context: &TaskContext,
        environment: &Snapshot,
        request: RunRequest,
        work_dir: &Path,
        budget: drive::BranchBudget,
    ) -> (Result<Run>, TransientDisposition) {
        if context.is_cancellation_requested() {
            return (
                Err(context.complete_cancelled()),
                TransientDisposition::ClearNow,
            );
        }
        if budget.expired_for_run(tokio::time::Instant::now()) {
            return (
                Err(drive::branch_list_timeout()),
                TransientDisposition::ClearNow,
            );
        }
        if environment.runtime().docker() {
            let run = start(context, environment, request, work_dir, None).await;
            return (run, TransientDisposition::ClearNow);
        }
        // 宿主的同步准备放在阻塞线程，取消或超时后迟到的准备不会启动进程。
        if !request.validate() {
            return (
                Err(CallError::invalid("SteamCMD 运行阶段和账号参数不匹配")),
                TransientDisposition::ClearNow,
            );
        }
        let Some(steamcmd_dir) = environment
            .settings
            .steamcmd_directory
            .clone()
            .filter(|path| !path.as_os_str().is_empty())
        else {
            return (
                Err(error(
                    CallCode::Unavailable,
                    "节点尚未配置宿主 SteamCMD 安装目录",
                )),
                TransientDisposition::ClearNow,
            );
        };
        let args = match host::launch_args(&request, work_dir, None) {
            Ok(args) => args,
            Err(failure) => return (Err(failure), TransientDisposition::ClearNow),
        };
        let profile = work_dir.to_owned();
        let nonce = request.nonce;
        let storage = self.storage.clone();
        crate::launch::prepare_and_spawn(
            move |handle: &crate::launch::PrepareHandle| {
                let tool = host::Tool::locate(&steamcmd_dir, request.disable_steamcmd_self_update)
                    .map_err(unavailable)?;
                tool.prepare_run(nonce, &profile, args, || handle.is_abandoned())
                    .map_err(host_start_error)
            },
            // 迟到的准备不再启动进程，只丢弃副本并清理自己占用的临时目录。
            move || {
                let _ = storage.clear_transient(nonce);
            },
            |prepared| {
                environment.begin()?;
                prepared.spawn().map(Run::Host).map_err(host_start_error)
            },
            || context.is_cancellation_requested(),
            context.cancelled(),
            || context.complete_cancelled(),
            budget,
        )
        .await
    }

    pub(crate) async fn probe(
        &self,
        environment: Environment,
        context: &TaskContext,
    ) -> Result<Value> {
        self.probe_with(
            &Snapshot::new(&self.config, environment, &self.storage)?,
            context,
        )
        .await
    }

    pub(crate) async fn install(&self, input: Environment, context: &TaskContext) -> Result<Value> {
        task_id(context)?;
        crate::install::run(&self.storage, &self.config, input, context).await
    }

    async fn probe_with(&self, environment: &Snapshot, context: &TaskContext) -> Result<Value> {
        let task = task_id(context)?;
        drive::phase(context, "probing").await;
        #[cfg(target_os = "linux")]
        if environment.runtime().docker() {
            environment.require_helper(
                &crate::linux::preflight(&context.bridge)
                    .await
                    .map_err(unavailable)?,
            )?;
        }
        let original = if environment.runtime().docker() {
            None
        } else {
            Some(tool(environment)?.probe_key().map_err(unavailable)?)
        };
        let nonce = Uuid::new_v4();
        let work_dir = self.storage.transient(nonce).map_err(unavailable)?;
        let run = start(
            context,
            environment,
            RunRequest {
                task_id: task,
                disable_steamcmd_self_update: environment.settings.disable_steamcmd_self_update,
                nonce,
                account_id: None,
                login_name: None,
                stage: Stage::Probe,
            },
            &work_dir,
            None,
        )
        .await;
        let result = match run {
            Ok(mut run) => drive::preflight(&mut run, context).await,
            Err(failure) => Err(failure),
        };
        if !unknown(&result) {
            self.storage.clear_transient(nonce).map_err(unavailable)?;
        }
        result?;
        if let Some(original) = original {
            if tool(environment)?.probe_key().map_err(unavailable)? != original {
                return Err(error(
                    CallCode::Unavailable,
                    "SteamCMD 探测期间工具已改变，请重新检查",
                ));
            }
            self.storage
                .probe_saved(&original, environment.managed)
                .map_err(unavailable)?;
        }
        Ok(json!({"ready":true,"platform":std::env::consts::OS}))
    }

    pub(crate) async fn auth(&self, request: AuthRequest, context: &TaskContext) -> Result<Value> {
        let task = task_id(context)?;
        let environment = Snapshot::new(&self.config, request.environment, &self.storage)?;
        let accounts = self.storage.read().map_err(unavailable)?;
        let id = accounts
            .identify_login(&request.login_name, request.account_id)
            .map_err(|_| {
                CallError::invalid("Steam 登录名或原账号标识不符；已存在的账号请用原标识重新认证")
            })?;
        let account = self
            .storage
            .lock_profile(id, environment.runtime())
            .map_err(unavailable)?;
        if request.account_id.is_some()
            && self.storage.read().map_err(unavailable)?.get(id).is_none()
        {
            return Err(error(
                CallCode::NotFound,
                "原 Steam 账号已删除；请刷新节点账号列表后重新选择",
            ));
        }
        if environment.runtime().docker() {
            account_idle(context, id, Some(&environment)).await?;
        }
        let session = self
            .broker
            .begin(&task.to_string(), id)
            .map_err(|_| error(CallCode::Unavailable, "已经有正在进行的 Steam 认证"))?;
        let created = account.prepare().map_err(unavailable)?;
        let fresh = request.account_id.is_none() && created;
        if request.account_id.is_none() && !created {
            return Err(error(
                CallCode::Unavailable,
                "新增 Steam 账号时私有目录已存在，未使用或清理该目录；请检查节点状态后重试",
            ));
        }
        let check_cancelled = || {
            if context.is_cancellation_requested() {
                if created {
                    account.clear().map_err(unavailable)?;
                }
                return Err(context.complete_cancelled());
            }
            Ok(())
        };
        let mut mode = AuthMode::Login {
            session: &session,
            fresh,
        };
        for stage in [Stage::Login, Stage::VerifyLogin] {
            check_cancelled()?;
            drive::phase(
                context,
                if stage == Stage::Login {
                    "authenticating"
                } else {
                    "verifyingCache"
                },
            )
            .await;
            let nonce = Uuid::new_v4();
            let launch = RunRequest {
                task_id: task,
                disable_steamcmd_self_update: environment.settings.disable_steamcmd_self_update,
                nonce,
                account_id: Some(id),
                login_name: Some(request.login_name.clone()),
                stage: stage.clone(),
            };
            let run = start(context, &environment, launch, &account.runtime, None).await;
            let login = match run {
                Ok(mut run) => drive::authenticate(&mut run, mode, context).await,
                Err(failure) => Err(failure),
            };
            mode = match login {
                Ok(receipt) => AuthMode::Cache(receipt),
                Err(failure) => {
                    if created && !matches!(failure.code, CallCode::OutcomeUnknown) {
                        account.clear().map_err(unavailable)?;
                    }
                    return Err(failure);
                }
            };
        }
        if !matches!(mode, AuthMode::Cache(AuthReceipt::Confirmed)) {
            return Err(error(
                CallCode::OutcomeUnknown,
                "未能确认 Steam 缓存复验终态，账号未登记；请按原任务核对，不要重放认证",
            ));
        }
        check_cancelled()?;
        let account = Account {
            account_id: id,
            login_name: request.login_name,
            authenticated_at_ms: now_ms()?,
        };
        self.storage
            .update(|accounts| {
                accounts
                    .authenticated(account.clone())
                    .map_err(|_| anyhow::anyhow!("Steam 账号归属在认证完成前已变更"))
            })
            .map_err(unavailable)?;
        Ok(json!({"account":account,"cacheVerified":true}))
    }

    pub(crate) async fn delete_account(&self, id: Uuid, context: &TaskContext) -> Result<Value> {
        let _ = task_id(context)?;
        let lease = self.storage.lock_account(id).map_err(unavailable)?;
        self.storage
            .read()
            .map_err(unavailable)?
            .get(id)
            .ok_or_else(|| error(CallCode::NotFound, "节点上没有此 Steam 账号"))?;
        if lease.runtime.try_exists().map_err(unavailable)? {
            account_idle(context, id, None).await?;
        }
        #[cfg(target_os = "linux")]
        self.storage
            .clear_native_account(&lease)
            .map_err(unavailable)?;
        lease.clear().map_err(unavailable)?;
        self.storage
            .update(|accounts| {
                accounts.forget(id).map_err(|_| {
                    anyhow::anyhow!("Steam 缓存已清理，但原账号状态已改变，请再次查询")
                })
            })
            .map_err(unavailable)?;
        Ok(json!({"accountId":id,"deleted":true}))
    }

    pub(crate) fn deployment_login(&self, game: &Game, choice: LoginChoice) -> Result<BoundLogin> {
        if game.action != Action::Install && choice == LoginChoice::Current {
            let scope = Scope::capture(&game.directory).map_err(|e| directory_error("解析", e))?;
            return self
                .storage
                .deployment(scope.path())
                .map_err(unavailable)?
                .filter(|record| record.app_id == game.app_id)
                .map(|record| record.login)
                .ok_or_else(|| {
                    error(
                        CallCode::NotFound,
                        "未找到此目录和 AppID 的首次部署记录，不能改用节点当前账号",
                    )
                });
        }
        self.storage
            .read()
            .map_err(unavailable)?
            .bind(choice)
            .map_err(|_| error(CallCode::NotFound, "指定 Steam 登录账号不在当前节点"))
    }

    pub(crate) async fn deploy(
        &self,
        environment: Environment,
        game: Game,
        login: BoundLogin,
        context: &TaskContext,
    ) -> Result<Value> {
        let task = task_id(context)?;
        game.validate_for(environment.runtime)?;
        let environment = Snapshot::new(&self.config, environment, &self.storage)?;
        let app = steamcmd::app_id(&game.app_id).expect("经过参数校验的 AppID");
        let account = self
            .resolve_login(login, context, environment.runtime())
            .await?;
        drive::phase(context, "checkingInstances").await;
        let mut scope = Scope::capture(&game.directory).map_err(|e| directory_error("解析", e))?;
        let private = Scope::capture(&self.state).map_err(unavailable)?;
        if scope.overlaps(&private) || scope.path().parent().is_none() {
            return Err(CallError::invalid(
                "游戏目录与节点私有状态重叠，或目标是卷根；不会启动部署",
            ));
        }
        if !environment.runtime().docker()
            && scope
                .overlaps(&Scope::capture(tool(&environment)?.directory()).map_err(unavailable)?)
        {
            return Err(CallError::invalid(
                "游戏目录与 SteamCMD 工具目录重叠；选择其他目录",
            ));
        }
        let had_directory = scope
            .path()
            .try_exists()
            .map_err(|e| directory_error("检查", e))?;
        if !had_directory && game.action != Action::Install {
            return Err(error(
                CallCode::NotFound,
                "原实例目录已丢失；未执行区分版本的维护操作",
            ));
        }
        let maintenance = Store::new(&self.state);
        maintenance
            .lock()
            .and_then(|mut guard| {
                guard.claim(Lease {
                    task,
                    instance: game.instance_id,
                    scope: scope.clone(),
                })
            })
            .map_err(unavailable)?;
        let before_run: Result<(DirectoryProof, bool)> = async {
            check_providers(context, task, &game, &environment).await?;
            let stored = self.storage.deployment(scope.path()).map_err(unavailable)?;
            if game.action == Action::Install && stored.is_some() {
                return Err(error(
                    CallCode::Unavailable,
                    "该目录已有 Steam 部署回执；请核对原实例，不能再次首次部署",
                ));
            }
            if game.action == Action::Install && !environment.runtime().is_default() {
                self.storage
                    .check_native_target(scope.path())
                    .map_err(unavailable)?;
            }
            if !had_directory {
                std::fs::create_dir_all(scope.path()).map_err(|e| directory_error("创建", e))?;
                let created =
                    Scope::capture(scope.path()).map_err(|e| directory_error("解析", e))?;
                maintenance
                    .lock()
                    .and_then(|mut guard| guard.bind_created(task, &scope, created.clone()))
                    .map_err(unavailable)?;
                scope = created;
            }
            let proof =
                host_directory_proof(scope.path()).map_err(|e| directory_error("核验", e))?;
            let owns_all = if game.action == Action::Install {
                std::fs::read_dir(scope.path())
                    .map_err(|e| directory_error("读取", e))?
                    .next()
                    .transpose()
                    .map_err(|e| directory_error("读取", e))?
                    .is_none()
            } else {
                game.maintenance_ownership(stored.as_ref(), &proof, environment.runtime())?
            };
            if !environment.runtime().is_default() {
                if game.action == Action::Install && !owns_all {
                    self.storage
                        .check_native_descendants(scope.path())
                        .map_err(unavailable)?;
                }
                // 重装前就验证宿主路径可传给 SteamCMD，且节点身份能创建并移除文件。
                if game
                    .action
                    .downloads(app, game.branch.clone(), game.directory_layout)
                    .args(Some(scope.path()), None)
                    .is_none()
                {
                    return Err(CallError::invalid(
                        "原生 SteamCMD 无法表示该目录；请检查双引号和控制字符后重试",
                    ));
                }
                tempfile::NamedTempFile::new_in(scope.path())
                    .map_err(|e| directory_error("试写", e))?
                    .close()
                    .map_err(|e| directory_error("清理试写文件", e))?;
            }
            if game.action == Action::Reinstall {
                if !owns_all || proof.birth.is_none() {
                    return Err(error(
                        CallCode::Unavailable,
                        "没有足够证据证明此目录全部内容属于原部署；未删除任何文件",
                    ));
                }
                if let Some((lease, details)) = &account {
                    drive::phase(context, "verifyingCache").await;
                    let mut verify = start(
                        context,
                        &environment,
                        RunRequest {
                            task_id: task,
                            disable_steamcmd_self_update: environment
                                .settings
                                .disable_steamcmd_self_update,
                            nonce: Uuid::new_v4(),
                            account_id: Some(details.account_id),
                            login_name: Some(details.login_name.clone()),
                            stage: Stage::VerifyLogin,
                        },
                        &lease.runtime,
                        None,
                    )
                    .await?;
                    drive::authenticate(
                        &mut verify,
                        AuthMode::Cache(AuthReceipt::Confirmed),
                        context,
                    )
                    .await?;
                } else {
                    self.probe_with(&environment, context).await?;
                }
                // 探测期间可能发生 helper 换代；旧 helper 即使通过探测也不能为新布局清空目录。
                if game.directory_layout == DirectoryLayout::Root
                    || (environment.runtime().docker()
                        && environment.settings.disable_steamcmd_self_update)
                    || !environment.runtime().is_default()
                {
                    check_providers(context, task, &game, &environment).await?;
                }
                if context.is_cancellation_requested() {
                    return Err(context.complete_cancelled());
                }
                clear_host_directory(scope.path(), &proof).map_err(|failure| {
                    if failure.kind() == std::io::ErrorKind::ConnectionAborted {
                        unknown_error(failure)
                    } else {
                        unavailable(failure)
                    }
                })?;
            }
            Ok((proof, owns_all))
        }
        .await;
        let (proof, owns_all) = match before_run {
            Ok(proof) => proof,
            Err(failure) => {
                if !matches!(failure.code, CallCode::OutcomeUnknown) {
                    maintenance
                        .lock()
                        .and_then(|mut guard| guard.release(task, &scope))
                        .map_err(unknown_error)?;
                }
                return Err(failure);
            }
        };
        let account_id = account.as_ref().map(|(_, details)| details.account_id);
        let result = download_stages(
            &self.storage,
            task,
            account.as_ref(),
            game.action,
            app,
            environment
                .runtime()
                .docker()
                .then_some(game.directory_layout),
            game.branch.clone(),
            |mut launch, profile, verifying| {
                launch.disable_steamcmd_self_update =
                    environment.settings.disable_steamcmd_self_update;
                let (environment, scope) = (&environment, &scope);
                async move {
                    let phase = if verifying {
                        "connectingForVerification"
                    } else {
                        "connecting"
                    };
                    drive::phase(context, phase).await;
                    if context.is_cancellation_requested() {
                        return Err(context.complete_cancelled());
                    }
                    let mut run =
                        start(context, environment, launch, &profile, Some(scope.path())).await?;
                    drive::download(&mut run, app, context, verifying).await
                }
            },
            // 下载进程确认结束后才核验安装清单；核验结果只决定任务结论，不再左右匿名 transient 的去留。
            || verify_install_for(&scope, &game, &proof, environment.runtime()),
        )
        .await;
        let receipt = result.and_then(|branch| {
            if context.is_cancellation_requested() {
                return Err(context.complete_cancelled());
            }
            self.storage
                .record_deployment(&DeploymentReceipt {
                    directory: scope.path().to_owned(),
                    runtime: environment.runtime(),
                    directory_layout: game.directory_layout,
                    proof,
                    app_id: game.app_id.clone(),
                    login,
                    owns_all,
                })
                .map_err(unknown_error)
                .map(|()| branch)
        });
        if !unknown(&receipt) {
            maintenance
                .lock()
                .and_then(|mut guard| guard.release(task, &scope))
                .map_err(unknown_error)?;
        }
        let branch = receipt?;
        let mut result = json!({"completed":true,"appId":game.app_id,"directory":scope.path(),"accountId":account_id,"branch":branch});
        if !game.directory_layout.is_legacy() {
            result["directoryLayout"] = json!(game.directory_layout);
        }
        Ok(result)
    }

    #[cfg(target_os = "linux")]
    pub(crate) async fn reconcile(&self, original: Uuid, context: &TaskContext) -> Result<Value> {
        let current = task_id(context)?;
        let old = context
            .tasks
            .get(original.to_string())
            .await
            .map_err(unavailable)?;
        if current == original
            || old.state != TaskState::OutcomeUnknown
            || !matches!(
                old.action.as_str(),
                "auth.run" | "environment.probe" | "deployment.run" | "branches.list"
            )
        {
            return Err(CallError::invalid("只能核对本插件结果未知的原 Steam 任务"));
        }
        if self
            .storage
            .native_marker(original)
            .try_exists()
            .map_err(unavailable)?
        {
            return Err(unavailable(
                "原任务使用宿主 SteamCMD，Docker 无法核实私有进程状态；已保留占用，请按原任务核对，不要重发",
            ));
        }
        let mut stream = context
            .bridge
            .open(
                protocol::DOCKER,
                protocol::HELPER,
                protocol::VERSION,
                "taskReconcile",
                crate::linux::object(&json!({"taskId":original})).map_err(unavailable)?,
            )
            .await
            .map_err(unavailable)?;
        // 只有原任务的 helper 明确回报已清理，才继续处理本插件自己的遗留状态。
        match tokio::time::timeout(Duration::from_secs(60), stream.recv()).await {
            Ok(Ok(Some(BridgeMessage::Event(event))))
                if event.get("type").and_then(Value::as_str) == Some("cleaned") =>
            {
                ()
            }
            Ok(Err(failure)) => return Err(unknown_error(failure)),
            _ => return Err(unknown_error("没有确认原 Steam helper 已清理")),
        };
        // 原号确认后只清理该任务两个下载阶段的匿名临时目录，不依赖桥回传路径或新任务。
        if old.action == "deployment.run" {
            for index in 0..2 {
                self.storage
                    .clear_transient(download_nonce(original, index))
                    .map_err(unknown_error)?;
            }
        }
        let book = Store::new(&self.state);
        let mut guard = book.lock().map_err(unknown_error)?;
        let original_lease = guard.get(original).cloned();
        if let Some(lease) = original_lease.as_ref() {
            guard
                .release(original, &lease.scope)
                .map_err(unknown_error)?;
        }
        drop(guard);
        if old.action == "branches.list" {
            // 分支查询不占目录租约；首次停机未确认而保留的临时目录按原任务确定性定位，
            // 目录不存在时视为已清理，重复核对与失败后重试都安全。
            self.storage
                .clear_transient(branch_transient_nonce(original))
                .map_err(|failure| {
                    error(
                        CallCode::OutcomeUnknown,
                        format!(
                            "原 Steam helper 已清理，但分支查询的临时目录未能删除：{failure:#}；请检查节点状态目录后重新核对"
                        ),
                    )
                })?;
        }
        Ok(
            json!({"originalTaskId":original,"helperCleaned":true,"leaseReleased":original_lease.is_some(),"originalOutcome":"outcomeUnknown"}),
        )
    }

    async fn resolve_login(
        &self,
        login: BoundLogin,
        context: &TaskContext,
        runtime: Runtime,
    ) -> Result<Option<(AccountLease, Account)>> {
        let BoundLogin::Account { account_id } = login else {
            return Ok(None);
        };
        let lease = self
            .storage
            .lock_profile(account_id, runtime)
            .map_err(unavailable)?;
        if runtime.docker() {
            account_idle(context, account_id, None).await?;
        }
        let account = self.storage.cached(&lease).map_err(|_| {
            error(
                CallCode::Unavailable,
                "[STEAM_AUTH_REQUIRED] 当前运行方式下原账号缓存不可用；请重新认证，不会自动改用其他账号",
            )
        })?;
        Ok(Some((lease, account)))
    }
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
async fn run_branch_preflight<T, E: std::fmt::Display>(
    work: impl Future<Output = std::result::Result<T, E>>,
    cancel: impl Future<Output = ()>,
    cancelled: impl FnOnce() -> CallError,
    deadline: tokio::time::Instant,
) -> Result<T> {
    let limit = (tokio::time::Instant::now() + BRANCHES_PREFLIGHT_LIMIT).min(deadline);
    match drive::until_interrupted(work, cancel, limit).await {
        drive::Progress::Done(Ok(value)) => Ok(value),
        drive::Progress::Done(Err(failure)) => Err(unavailable(failure)),
        drive::Progress::Interrupted(drive::Interrupt::Cancelled) => Err(cancelled()),
        drive::Progress::Interrupted(drive::Interrupt::Expired) => Err(error(
            CallCode::Unavailable,
            "[STEAM_BRANCH_LIST_TIMEOUT] Steam 公开分支查询预检超时；请检查节点 Docker 状态后重试",
        )),
    }
}

/// 为 `branches.list` 任务确定性派生专属临时目录标识（RFC 4122 v5 形状）：
/// 不依赖易失内存或额外目录租约，也不与 `Uuid::new_v4()` 产生的一次性 nonce 碰撞，
/// 便于 Linux `operation.reconcile` 在收到 `cleaned` 后精确清理原临时目录。
pub(crate) fn branch_transient_nonce(task: Uuid) -> Uuid {
    transient_nonce(task, b"gsm.steam.deployment.branches.transient.v1:")
}

fn download_nonce(task: Uuid, index: usize) -> Uuid {
    transient_nonce(
        task,
        if index == 0 {
            b"gsm.steam.download.v1:"
        } else {
            b"gsm.steam.verify.v1:"
        },
    )
}

fn transient_nonce(task: Uuid, namespace: &[u8]) -> Uuid {
    use sha2::{Digest, Sha256};
    let digest = Sha256::new()
        .chain_update(namespace)
        .chain_update(task.as_bytes())
        .finalize();
    let mut bytes = [0u8; 16];
    bytes.copy_from_slice(&digest[..16]);
    bytes[6] = (bytes[6] & 0x0f) | 0x50;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    Uuid::from_bytes(bytes)
}

async fn with_transient_nonce<T, F: Future<Output = (Result<T>, TransientDisposition)>>(
    storage: &Storage,
    nonce: Uuid,
    run: impl FnOnce(PathBuf) -> F,
) -> Result<T> {
    let work_dir = storage.transient(nonce).map_err(unavailable)?;
    let (outcome, disposition) = run(work_dir).await;
    // 结果未知时保留目录等待核对；已移交给迟到准备线程时调用方不再触碰目录。
    if !unknown(&outcome) && disposition == TransientDisposition::ClearNow {
        storage.clear_transient(nonce).map_err(unavailable)?;
    }
    outcome
}

/// 逐阶段下载，每个阶段下载结束后核验安装。两步的结果分开处理：
/// - 匿名 transient 的去留只取决于下载进程的收尾。停机未确认（`OutcomeUnknown`）时保留目录等待核对；
///   进程确认退出后即清理，之后的安装核验无论成功与否都不再占用它。
/// - 安装核验只决定任务结论；核验失败（含结果未知）不进入下一阶段，部署目录租约仍由调用方按结论处置。
#[allow(clippy::too_many_arguments)]
async fn download_stages<T, F: Future<Output = Result<()>>>(
    storage: &Storage,
    task: Uuid,
    account: Option<&(AccountLease, Account)>,
    action: Action,
    app: NonZeroU32,
    docker_layout: Option<DirectoryLayout>,
    branch: Option<String>,
    mut download: impl FnMut(RunRequest, PathBuf, bool) -> F,
    mut verify: impl FnMut() -> Result<T>,
) -> Result<T> {
    let stages = if docker_layout.is_some() && action == Action::Install {
        &[Action::Update, Action::Validate][..]
    } else {
        std::slice::from_ref(&action)
    };
    let mut value = None;
    for (index, stage) in stages.iter().enumerate() {
        // 目录占用和账号租约属于整个任务，helper 与匿名缓存则按每次调用隔离。
        let nonce = if docker_layout == Some(DirectoryLayout::Root) && account.is_none() {
            download_nonce(task, index)
        } else {
            Uuid::new_v4()
        };
        let profile = match account {
            Some((guard, _)) => guard.runtime.clone(),
            None => storage.transient(nonce).map_err(unknown_error)?,
        };
        let launch = RunRequest {
            task_id: task,
            disable_steamcmd_self_update: false,
            nonce,
            account_id: account.map(|(_, details)| details.account_id),
            login_name: account.map(|(_, details)| details.login_name.clone()),
            // 同一任务的各阶段使用相同分支，未指定时不向 helper 传该字段。
            stage: stage.downloads(app, branch.clone(), docker_layout.unwrap_or_default()),
        };
        let downloaded = download(launch, profile, index > 0).await;
        if account.is_none() && !unknown(&downloaded) {
            storage.clear_transient(nonce).map_err(unknown_error)?;
        }
        downloaded?;
        value = Some(verify()?);
    }
    value.ok_or_else(|| error(CallCode::Internal, "Steam 部署没有可执行的下载阶段"))
}

fn directory_error(step: &str, cause: impl Into<anyhow::Error>) -> CallError {
    let cause = cause.into();
    if cause
        .downcast_ref::<std::io::Error>()
        .is_some_and(|e| e.kind() == std::io::ErrorKind::PermissionDenied)
    {
        return error(
            CallCode::Unavailable,
            format!(
                "[STEAM_DIRECTORY_DENIED] {step}部署目录时系统拒绝访问；请检查节点运行账户对上级目录的访问及目标目录读写权限，或另选可写目录后重试"
            ),
        );
    }
    unavailable(format!("{step}部署目录失败：{cause:#}"))
}

/// 返回目标 AppID 安装清单中的实际分支；缺失或为空的 `BetaKey` 按 `public` 解释。
fn installed_branch(game_dir: &Path, app_id: &str) -> Result<String> {
    let manifest = game_dir
        .join("steamapps")
        .join(format!("appmanifest_{app_id}.acf"));
    if !std::fs::symlink_metadata(&manifest).is_ok_and(|meta| meta.is_file() && meta.len() > 0) {
        return Err(error(
            CallCode::OutcomeUnknown,
            "SteamCMD 已退出，但部署目录中未找到此 AppID 对应的安装清单；请核对，不要重复提交",
        ));
    }
    let mut content = Vec::new();
    let read = std::fs::File::open(&manifest)
        .and_then(|file| file.take(MANIFEST_LIMIT + 1).read_to_end(&mut content));
    if !read.is_ok_and(|read| read as u64 <= MANIFEST_LIMIT) {
        return Err(error(
            CallCode::OutcomeUnknown,
            "SteamCMD 已退出，但无法读取此 AppID 对应的安装清单，未核验安装分支；请核对，不要重复提交",
        ));
    }
    let malformed = || {
        error(
            CallCode::OutcomeUnknown,
            "SteamCMD 已退出，但安装清单损坏或不能确认其 AppID 与请求一致，未核验安装分支；请核对原任务，不要重复提交",
        )
    };
    let text = std::str::from_utf8(&content).map_err(|_| malformed())?;
    let beta_key = vdf::parse_manifest_beta_key(app_id, text).map_err(|_| malformed())?;
    Ok(beta_key.unwrap_or_else(|| "public".to_owned()))
}

/// 核对目标目录和安装清单；只有显式指定分支时才要求清单与请求一致。
fn verify_install_for(
    scope: &Scope,
    game: &Game,
    proof: &DirectoryProof,
    runtime: Runtime,
) -> Result<String> {
    let current = Scope::capture(scope.path()).map_err(unknown_error)?;
    if !scope.matches_directory(&current)
        || host_directory_proof(scope.path()).map_err(unknown_error)? != *proof
    {
        return Err(error(
            CallCode::OutcomeUnknown,
            "SteamCMD 完成后目标目录身份已改变；请核对原任务",
        ));
    }
    let game_dir = if runtime.docker() && game.directory_layout.is_legacy() {
        scope.path().join("server")
    } else {
        scope.path().to_owned()
    };
    let actual = installed_branch(&game_dir, &game.app_id)?;
    if let Some(requested) = game.branch.as_deref()
        && actual != requested
    {
        return Err(error(
            CallCode::Unavailable,
            format!(
                "[STEAM_BRANCH_MISMATCH] Steam 分支未生效（请求 {requested}，安装清单为 {actual}）；文件已保留，请核对分支名或访问权限后重试"
            ),
        ));
    }
    Ok(actual)
}

fn require_app_info(reply: &gsm_plugin_sdk::Object) -> Result<()> {
    require_capability(reply, "prefetchAppInfo", "Steam 应用配置预取", "0.2.8")
}

fn require_beta_branch(reply: &gsm_plugin_sdk::Object) -> Result<()> {
    require_capability(reply, "betaBranch", "Steam 分支下载", "0.2.13")
}

/// 只有 Linux 经 Docker helper 查询分支时需要核对；Windows 直接运行节点私有 SteamCMD。
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn require_app_info_inspect(reply: &gsm_plugin_sdk::Object) -> Result<()> {
    require_capability(reply, "inspectAppInfo", "Steam 应用分支查询", "0.2.13")
}

/// 能力位必须显式为 true；旧 helper 的回执没有这些字段。
fn require_capability(
    reply: &gsm_plugin_sdk::Object,
    capability: &str,
    feature: &str,
    version: &str,
) -> Result<()> {
    if !supports(reply, capability) {
        return Err(unavailable(format!(
            "Docker helper 未确认支持 {feature}；请将 process.docker 更新至 {version} 或更高版本后重试"
        )));
    }
    Ok(())
}

fn supports(reply: &gsm_plugin_sdk::Object, capability: &str) -> bool {
    reply.get(capability) == Some(&Value::Bool(true))
}

async fn check_providers(
    context: &TaskContext,
    task: Uuid,
    game: &Game,
    environment: &Snapshot,
) -> Result<()> {
    let owner = if environment.runtime().docker() {
        protocol::DOCKER
    } else {
        protocol::NATIVE
    };
    let providers: &[&str] = if environment.runtime().docker() {
        &[protocol::DOCKER, protocol::NATIVE]
    } else {
        &[protocol::NATIVE]
    };
    for provider in providers {
        let failure = || {
            unavailable(if *provider == protocol::NATIVE {
                "[STEAM_NATIVE_CHECK_FAILED] 原生实例停止状态或目录独占检查失败；请核对实例、工作目录及 Runner 版本后重试"
            } else if !game.directory_layout.is_legacy() {
                "[STEAM_DOCKER_CHECK_FAILED] 未确认 Docker 支持 Steam 根目录布局、实例已停止且目录独占；请核对 process.docker 0.2.17 或更高版本和原数据挂载后重试"
            } else {
                "[STEAM_DOCKER_CHECK_FAILED] Docker 实例停止状态或目录独占检查失败；请核对容器及数据挂载后重试"
            })
        };
        let owning_provider = *provider == owner;
        let request = CheckRequest {
            task_id: task,
            minecraft: None,
            instance_id: if owning_provider {
                game.instance_id
            } else {
                None
            },
            revision: if owning_provider {
                game.revision.clone()
            } else {
                None
            },
        };
        let mut parameters = json!(request).as_object().cloned().unwrap_or_default();
        // 只给 Docker 传新布局，原生提供方仍按原协议检查目录重叠。
        if *provider == protocol::DOCKER && !game.directory_layout.is_legacy() {
            parameters.insert("directoryLayout".into(), json!(game.directory_layout));
        }
        let mut stream = context
            .bridge
            .open(
                provider,
                protocol::MAINTENANCE,
                protocol::VERSION,
                "check",
                parameters,
            )
            .await
            .map_err(|_| failure())?;
        match tokio::time::timeout(Duration::from_secs(10), stream.recv()).await {
            Ok(Ok(Some(BridgeMessage::Event(result))))
                if result.get("safe") == Some(&Value::Bool(true)) =>
            {
                // 不能仅依赖先前的环境探测；重装清空目录前也要核对当前 helper。
                if *provider == protocol::DOCKER {
                    require_app_info(&result)?;
                    if !game.directory_layout.is_legacy() {
                        require_capability(&result, "rootLayout", "Steam 根目录安装", "0.2.17")?;
                    }
                    // 未指定分支的部署不要求新能力，旧 helper 0.2.8 仍可完成。
                    if game.branch.is_some() {
                        require_beta_branch(&result)?;
                    }
                    environment.require_helper(&result)?;
                }
            }
            _ => return Err(failure()),
        }
    }
    Ok(())
}

pub(crate) fn imports() -> Vec<BridgeCapability> {
    let mut imports = vec![capability(
        protocol::NATIVE,
        protocol::MAINTENANCE,
        protocol::MAINTENANCE_OPERATIONS,
    )];
    imports.push(BridgeCapability {
        operations: vec!["request".into()],
        ..gsm_network_sdk::import()
    });
    if cfg!(target_os = "linux") {
        imports.push(capability(
            protocol::DOCKER,
            protocol::MAINTENANCE,
            protocol::MAINTENANCE_OPERATIONS,
        ));
        imports.push(capability(
            protocol::DOCKER,
            protocol::HELPER,
            protocol::HELPER_OPERATIONS,
        ));
    }
    imports
}

fn capability(provider: &str, contract: &str, operations: &[&str]) -> BridgeCapability {
    BridgeCapability {
        provider_id: provider.into(),
        contract: contract.into(),
        version: protocol::VERSION,
        operations: operations
            .iter()
            .map(|operation| (*operation).into())
            .collect(),
    }
}

#[cfg(target_os = "linux")]
async fn account_idle(
    context: &TaskContext,
    account_id: Uuid,
    environment: Option<&Snapshot>,
) -> Result<()> {
    let mut stream = context
        .bridge
        .open(
            protocol::DOCKER,
            protocol::HELPER,
            protocol::VERSION,
            "accountIdle",
            json!({"accountId":account_id})
                .as_object()
                .cloned()
                .unwrap_or_default(),
        )
        .await
        .map_err(unavailable)?;
    match tokio::time::timeout(Duration::from_secs(10), stream.recv()).await {
        Ok(Ok(Some(BridgeMessage::Event(result))))
            if result.get("safe") == Some(&Value::Bool(true)) =>
        {
            if let Some(environment) = environment {
                environment.require_helper(&result)?;
            }
            Ok(())
        }
        _ => Err(error(
            CallCode::Unavailable,
            "未确认该 Steam 账号无在途 helper；请先查询原任务",
        )),
    }
}

#[cfg(windows)]
async fn account_idle(_: &TaskContext, _: Uuid, _: Option<&Snapshot>) -> Result<()> {
    Ok(())
}

fn tool(environment: &Snapshot) -> Result<host::Tool> {
    let path = environment
        .settings
        .steamcmd_directory
        .as_deref()
        .filter(|p| !p.as_os_str().is_empty())
        .ok_or_else(|| error(CallCode::Unavailable, "节点尚未配置宿主 SteamCMD 安装目录"))?;
    host::Tool::locate(path, environment.settings.disable_steamcmd_self_update).map_err(unavailable)
}

pub(crate) fn host_start_error(cause: anyhow::Error) -> CallError {
    if cause.to_string().starts_with("[STEAM_") {
        return unavailable(cause);
    }
    let code = cause
        .downcast_ref::<std::io::Error>()
        .and_then(|e| e.raw_os_error());
    let reason = code
        .map(|code| format!("（系统错误 {code}）"))
        .unwrap_or_default();
    #[cfg(target_os = "linux")]
    let reason = format!("{reason}；请核对脚本解释器、32 位运行库与 pidfd 支持");
    unavailable(format!(
        "[STEAM_START_FAILED] 无法启动节点私有 SteamCMD 会话{reason}；请检查工具、运行目录与控制台权限后重试"
    ))
}

async fn start(
    context: &TaskContext,
    environment: &Snapshot,
    request: RunRequest,
    profile: &Path,
    target: Option<&Path>,
) -> Result<Run> {
    if !request.validate() {
        return Err(CallError::invalid("SteamCMD 运行阶段和账号参数不匹配"));
    }
    #[cfg(target_os = "linux")]
    if environment.runtime().docker() {
        environment.begin()?;
        crate::policy::existing(profile, request.disable_steamcmd_self_update)
            .map_err(unavailable)?;
        return crate::linux::Run::start(&context.bridge, &request)
            .await
            .map(Run::Docker)
            .map_err(unknown_error);
    }
    let args = host::launch_args(&request, profile, target)?;
    let prepared = tokio::task::block_in_place(|| {
        tool(environment)?
            .prepare_run(request.nonce, profile, args, || {
                context.is_cancellation_requested()
            })
            .map_err(host_start_error)
    });
    if context.is_cancellation_requested() {
        return Err(context.complete_cancelled());
    }
    let prepared = prepared?;
    environment.begin()?;
    prepared.spawn().map(Run::Host).map_err(host_start_error)
}

pub(crate) fn task_id(context: &TaskContext) -> Result<Uuid> {
    context
        .task_id
        .as_deref()
        .and_then(|id| Uuid::parse_str(id).ok())
        .filter(|id| !id.is_nil())
        .ok_or_else(|| CallError::invalid("Steam 长操作必须由宿主持久任务派发"))
}

pub(crate) fn unavailable(details: impl std::fmt::Display) -> CallError {
    error(CallCode::Unavailable, format!("{details}"))
}

fn unknown_error(details: impl std::fmt::Display) -> CallError {
    error(
        CallCode::OutcomeUnknown,
        format!("Steam 原操作需要核实：{details}"),
    )
}

fn unknown<T>(result: &Result<T>) -> bool {
    result
        .as_ref()
        .is_err_and(|failure| matches!(failure.code, CallCode::OutcomeUnknown))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    fn verify_install(scope: &Scope, game: &Game, proof: &DirectoryProof) -> Result<String> {
        verify_install_for(scope, game, proof, Runtime::default())
    }

    fn private_state() -> (tempfile::TempDir, Storage) {
        let temp = tempfile::tempdir().unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(temp.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        let storage = Storage::open(temp.path()).unwrap();
        (temp, storage)
    }

    #[test]
    fn native_target_cannot_overlap_legacy_game_in_either_direction() {
        let (_state, storage) = private_state();
        let parent = tempfile::tempdir().unwrap();
        let path = parent.path().canonicalize().unwrap();
        let old = path.join("game");
        std::fs::create_dir_all(old.join("server")).unwrap();
        let receipt = DeploymentReceipt {
            directory: old.clone(),
            runtime: Runtime::default(),
            directory_layout: DirectoryLayout::Legacy,
            proof: host_directory_proof(&old).unwrap(),
            app_id: "896660".into(),
            login: BoundLogin::Anonymous,
            owns_all: true,
        };
        assert!(json!(receipt).get("runtime").is_none());
        storage.record_deployment(&receipt).unwrap();
        assert!(storage.check_native_target(&old.join("server")).is_err());
        assert!(storage.check_native_descendants(&path).is_err());
        assert!(storage.check_native_target(&path.join("game2")).is_ok());
        assert!(
            storage
                .check_native_descendants(&path.join("game2"))
                .is_ok()
        );
    }

    #[test]
    fn steam_layout_is_bound_to_the_original_directory_before_maintenance() {
        let (state, storage) = private_state();
        let temp = tempfile::tempdir().unwrap();
        let scope = Scope::capture(temp.path()).unwrap();
        let path = scope.path();
        let proof = host_directory_proof(path).unwrap();
        let mut game: Game = serde_json::from_value(json!({"directory":path,"appId":"896660","action":"reinstall","instanceId":Uuid::new_v4(),"revision":"1","confirmReinstall":true})).unwrap();
        assert!(json!(game).get("directoryLayout").is_none());
        for layout in [DirectoryLayout::Root, DirectoryLayout::Legacy] {
            let record = DeploymentReceipt {
                directory: path.to_owned(),
                runtime: Runtime::default(),
                directory_layout: layout,
                app_id: game.app_id.clone(),
                proof: proof.clone(),
                login: BoundLogin::Anonymous,
                owns_all: true,
            };
            storage.record_deployment(&record).unwrap();
            let saved = Storage::open(state.path())
                .unwrap()
                .deployment(path)
                .unwrap()
                .unwrap();
            assert_eq!(
                json!(saved).get("directoryLayout").is_none(),
                layout.is_legacy()
            );
            for requested in [DirectoryLayout::Legacy, DirectoryLayout::Root] {
                game.directory_layout = requested;
                assert_eq!(
                    game.validate_for(Runtime::default()).is_ok(),
                    cfg!(target_os = "linux") || requested.is_legacy()
                );
                assert_eq!(
                    game.maintenance_ownership(Some(&saved), &proof, Runtime::default())
                        .is_ok(),
                    requested == layout
                );
                assert!(
                    game.maintenance_ownership(None, &proof, Runtime::default())
                        .is_err()
                );
                #[cfg(target_os = "linux")]
                {
                    assert_eq!(
                        game.validate_for(Runtime::Native).is_ok(),
                        requested.is_legacy()
                    );
                    assert!(
                        game.maintenance_ownership(Some(&saved), &proof, Runtime::Native)
                            .is_err()
                    );
                }
            }
            #[cfg(target_os = "linux")]
            if layout.is_legacy() {
                game.directory_layout = DirectoryLayout::Legacy;
                let native = DeploymentReceipt {
                    runtime: Runtime::Native,
                    ..saved
                };
                storage.record_deployment(&native).unwrap();
                let saved = storage.deployment(path).unwrap().unwrap();
                assert!(
                    game.maintenance_ownership(Some(&saved), &proof, Runtime::Native)
                        .is_ok()
                );
                assert!(
                    game.maintenance_ownership(Some(&saved), &proof, Runtime::default())
                        .is_err()
                );
            }
        }
    }

    #[test]
    fn steam_layout_reads_only_the_selected_manifest() {
        let temp = tempfile::tempdir().unwrap();
        let scope = Scope::capture(temp.path()).unwrap();
        let proof = host_directory_proof(scope.path()).unwrap();
        let mut game: Game = serde_json::from_value(json!({"directory":scope.path(),"appId":"896660","action":"install","directoryLayout":"root"})).unwrap();
        for (dir, branch) in [("server/steamapps", "old"), ("steamapps", "new")] {
            let dir = scope.path().join(dir);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(
                dir.join("appmanifest_896660.acf"),
                format!(
                    r#""AppState" {{ "appid" "896660" "UserConfig" {{"BetaKey" "{branch}"}} }}"#
                ),
            )
            .unwrap();
            if branch == "old" {
                assert!(matches!(
                    verify_install(&scope, &game, &proof).unwrap_err().code,
                    CallCode::OutcomeUnknown
                ));
            }
        }
        assert_eq!(
            verify_install(&scope, &game, &proof).ok().as_deref(),
            Some("new")
        );
        game.directory_layout = DirectoryLayout::Legacy;
        #[cfg(target_os = "linux")]
        assert_eq!(
            verify_install_for(&scope, &game, &proof, Runtime::Native)
                .ok()
                .as_deref(),
            Some("new")
        );
        assert_eq!(
            verify_install(&scope, &game, &proof).ok().as_deref(),
            Some(if cfg!(target_os = "linux") {
                "old"
            } else {
                "new"
            })
        );
    }

    #[test]
    fn docker_requires_explicit_app_info_support() {
        for reply in [
            json!({"safe":true}),
            json!({"imageId":"fixture", "prefetchAppInfo":false}),
            json!({"prefetchAppInfo":"true"}),
        ] {
            let error = require_app_info(reply.as_object().unwrap()).unwrap_err();
            assert!(error.message.contains("process.docker"));
        }
        assert!(require_app_info(json!({"prefetchAppInfo":true}).as_object().unwrap()).is_ok());
    }

    #[test]
    fn branch_capabilities_require_a_helper_that_advertises_them() {
        let legacy = json!({"safe":true,"prefetchAppInfo":true,"imageId":"fixture"});
        assert!(require_app_info(legacy.as_object().unwrap()).is_ok());
        let checks: [fn(&gsm_plugin_sdk::Object) -> Result<()>; 2] =
            [require_beta_branch, require_app_info_inspect];
        for check in checks {
            let failure = check(legacy.as_object().unwrap()).unwrap_err();
            assert!(matches!(failure.code, CallCode::Unavailable));
            assert!(
                failure
                    .message
                    .contains("process.docker 更新至 0.2.13 或更高版本"),
                "{}",
                failure.message
            );
        }
        for partial in [
            json!({"betaBranch":true}),
            json!({"inspectAppInfo":true}),
            json!({"betaBranch":"true","inspectAppInfo":1}),
        ] {
            let reply = partial.as_object().unwrap();
            assert_eq!(
                require_beta_branch(reply).is_ok(),
                partial["betaBranch"] == json!(true),
                "{partial}"
            );
            assert_eq!(
                require_app_info_inspect(reply).is_ok(),
                partial["inspectAppInfo"] == json!(true)
            );
        }
        let current = json!({"prefetchAppInfo":true,"betaBranch":true,"inspectAppInfo":true});
        let reply = current.as_object().unwrap();
        assert!(require_app_info(reply).is_ok());
        assert!(require_beta_branch(reply).is_ok());
        assert!(require_app_info_inspect(reply).is_ok());
        assert!(supports(reply, "betaBranch") && supports(reply, "inspectAppInfo"));
        assert!(!supports(legacy.as_object().unwrap(), "inspectAppInfo"));
        assert!(!supports(legacy.as_object().unwrap(), "betaBranch"));
    }

    #[test]
    fn installed_branch_comes_from_the_manifest_and_mismatch_is_reported() {
        let temp = tempfile::tempdir().unwrap();
        let scope = Scope::capture(temp.path()).unwrap();
        let proof = host_directory_proof(scope.path()).unwrap();
        let game = |branch: Option<&str>| Game {
            action: Action::Install,
            app_id: "896660".into(),
            directory: temp.path().to_owned(),
            directory_layout: DirectoryLayout::Legacy,
            instance_id: None,
            revision: None,
            confirm_reinstall: false,
            branch: branch.map(str::to_owned),
        };
        // 清单路径以校验后的目录为准：临时目录本身可能经过符号链接。
        let manifests = if cfg!(target_os = "linux") {
            scope.path().join("server").join("steamapps")
        } else {
            scope.path().join("steamapps")
        };
        std::fs::create_dir_all(&manifests).unwrap();
        let manifest = manifests.join("appmanifest_896660.acf");
        let missing = verify_install(&scope, &game(None), &proof).unwrap_err();
        assert!(matches!(missing.code, CallCode::OutcomeUnknown));
        for (content, actual) in [
            (r#""AppState" { "appid" "896660" }"#, "public"),
            (
                r#""AppState" { "appid" "896660" "UserConfig" { "betakey" "" } }"#,
                "public",
            ),
            (
                r#""AppState" { "appid" "896660" "UserConfig" { "BetaKey" "beta-1.2_pre" } }"#,
                "beta-1.2_pre",
            ),
        ] {
            std::fs::write(&manifest, content).unwrap();
            let other = if actual == "public" { "beta" } else { "public" };
            let installed = |branch| match verify_install(&scope, &game(branch), &proof) {
                Ok(found) => assert!(found == actual, "{found}"),
                Err(failure) => panic!("{:?} {}", failure.code, failure.message),
            };
            installed(None);
            installed(Some(actual));
            let mismatch = verify_install(&scope, &game(Some(other)), &proof).unwrap_err();
            assert!(matches!(mismatch.code, CallCode::Unavailable));
            assert!(
                mismatch
                    .message
                    .starts_with("[STEAM_BRANCH_MISMATCH] Steam 分支未生效")
            );
        }
        std::fs::write(&manifest, "").unwrap();
        assert!(matches!(
            verify_install(&scope, &game(None), &proof)
                .unwrap_err()
                .code,
            CallCode::OutcomeUnknown
        ));
        // 即使文件名正确，只要清单内部身份或结构不可靠，就不能归一成 public。
        for broken in [
            r#""AppState" { "app\id" "896660" }"#,
            r#""AppState" {}"#,
            r#""AppState" { "appid" "896661" "UserConfig" { "BetaKey" "public" } }"#,
            r#""AppState" { "appid" "896660" "UserConfig" { "BetaKey" "beta"#,
            r#""AppState" { "appid" "896660" "UserConfig" { "BetaKey" "beta" }"#,
            r#""AppState" { "appid" "896660" } }"#,
            r#""UserConfig" { "BetaKey" "beta" }"#,
            // 错误类型不是缺键或空字符串。
            r#""AppState" { "appid" "896660" "UserConfig" "" }"#,
            r#""AppState" { "appid" "896660" "UserConfig" "public" }"#,
            r#""AppState" { "appid" "896660" "UserConfig" { "BetaKey" {} } }"#,
            r#""AppState" { "appid" "896660" "UserConfig" { "BetaKey" "public" "BetaKey" {} } }"#,
        ] {
            std::fs::write(&manifest, broken).unwrap();
            for requested in [None, Some("public"), Some("beta")] {
                let failure = verify_install(&scope, &game(requested), &proof).unwrap_err();
                assert!(
                    matches!(failure.code, CallCode::OutcomeUnknown),
                    "{broken:?} requested={requested:?} got {:?}",
                    failure.code
                );
            }
        }
        std::fs::write(&manifest, vec![b'x'; MANIFEST_LIMIT as usize + 1]).unwrap();
        let oversized = verify_install(&scope, &game(None), &proof).unwrap_err();
        assert!(matches!(oversized.code, CallCode::OutcomeUnknown));
        std::fs::remove_file(&manifest).unwrap();
        std::fs::create_dir(&manifest).unwrap();
        assert!(verify_install(&scope, &game(None), &proof).is_err());
    }

    #[test]
    fn verify_install_rejects_invalid_utf8_manifest_even_for_public_branch() {
        let temp = tempfile::tempdir().unwrap();
        let scope = Scope::capture(temp.path()).unwrap();
        let proof = host_directory_proof(scope.path()).unwrap();
        let manifests = if cfg!(target_os = "linux") {
            scope.path().join("server").join("steamapps")
        } else {
            scope.path().join("steamapps")
        };
        std::fs::create_dir_all(&manifests).unwrap();
        let manifest = manifests.join("appmanifest_896660.acf");
        std::fs::write(
            &manifest,
            b"\"AppState\" { \"appid\" \"896660\" \"UserConfig\" { \"BetaK\xffy\" \"beta\" } }",
        )
        .unwrap();
        for requested in [Some("public"), None, Some("beta")] {
            let game = Game {
                action: Action::Install,
                app_id: "896660".into(),
                directory: temp.path().to_owned(),
                directory_layout: DirectoryLayout::Legacy,
                instance_id: None,
                revision: None,
                confirm_reinstall: false,
                branch: requested.map(str::to_owned),
            };
            let failure = verify_install(&scope, &game, &proof).unwrap_err();
            assert!(
                matches!(failure.code, CallCode::OutcomeUnknown),
                "requested={requested:?} got {:?}: {}",
                failure.code,
                failure.message
            );
        }
    }

    #[tokio::test]
    async fn branch_stream_interruption_clears_transient_only_when_stop_confirms_cleanup() {
        let (_temp, storage) = private_state();
        let budget = drive::BranchBudget::for_branches(tokio::time::Instant::now());
        let cleaned_nonce = Uuid::new_v4();
        let cleaned = with_transient_nonce(&storage, cleaned_nonce, |dir| {
            assert!(dir.is_dir());
            async {
                (
                    drive::settle_inspect(
                        drive::Progress::Done(Err(anyhow::anyhow!("stream broken"))),
                        || error(CallCode::Cancelled, ""),
                        || std::future::ready(Ok(())),
                        budget,
                    )
                    .await,
                    TransientDisposition::ClearNow,
                )
            }
        })
        .await
        .unwrap_err();
        assert!(matches!(cleaned.code, CallCode::Unavailable));
        assert!(!storage.transient_path(cleaned_nonce).exists());

        let retained_nonce = Uuid::new_v4();
        let unconfirmed = with_transient_nonce(&storage, retained_nonce, |dir| {
            assert!(dir.is_dir());
            async {
                (
                    drive::settle_inspect(
                        drive::Progress::Done(Err(anyhow::anyhow!("stream broken"))),
                        || error(CallCode::Cancelled, ""),
                        || std::future::ready(Err(anyhow::anyhow!("reconcile failed"))),
                        budget,
                    )
                    .await,
                    TransientDisposition::ClearNow,
                )
            }
        })
        .await
        .unwrap_err();
        assert!(matches!(unconfirmed.code, CallCode::OutcomeUnknown));
        assert!(storage.transient_path(retained_nonce).is_dir());
        storage.clear_transient(retained_nonce).unwrap();
    }

    #[tokio::test]
    async fn transient_directory_is_cleared_only_by_its_confirmed_owner() {
        let (_temp, storage) = private_state();
        // 明确结束且已无进程：由当前调用清理。
        let nonce = Uuid::new_v4();
        let value = with_transient_nonce(&storage, nonce, |dir| async move {
            assert!(dir.is_dir());
            (Ok(7), TransientDisposition::ClearNow)
        })
        .await;
        assert_eq!(value.ok(), Some(7));
        assert!(!storage.transient_path(nonce).exists());

        // 结果未知（如停机未确认）：即使调用方声称可以清理，也保留目录等待核对。
        let nonce = Uuid::new_v4();
        let failure = with_transient_nonce(&storage, nonce, |_| async {
            (
                Err::<(), _>(error(CallCode::OutcomeUnknown, "fixture")),
                TransientDisposition::ClearNow,
            )
        })
        .await
        .unwrap_err();
        assert!(matches!(failure.code, CallCode::OutcomeUnknown));
        assert!(storage.transient_path(nonce).is_dir());

        // 清理所有权已交给迟到的准备线程：结果已知，调用方也不触碰目录。
        let nonce = Uuid::new_v4();
        let failure = with_transient_nonce(&storage, nonce, |_| async {
            (
                Err::<(), _>(error(CallCode::Cancelled, "")),
                TransientDisposition::HandedOff,
            )
        })
        .await
        .unwrap_err();
        assert!(matches!(failure.code, CallCode::Cancelled));
        assert!(storage.transient_path(nonce).is_dir());
        storage.clear_transient(nonce).unwrap();

        // 清理失败如实报告，不伪报成功。
        let nonce = Uuid::new_v4();
        let blocked = storage.transient_path(nonce);
        let failure = with_transient_nonce(&storage, nonce, |dir| async move {
            std::fs::remove_dir(&dir).unwrap();
            std::fs::write(&dir, b"fixture").unwrap();
            (Ok(()), TransientDisposition::ClearNow)
        })
        .await
        .unwrap_err();
        assert!(matches!(failure.code, CallCode::Unavailable));
        assert!(blocked.is_file());
        std::fs::remove_file(&blocked).unwrap();
    }

    #[test]
    fn branch_transient_nonce_is_deterministic_private_and_distinct_per_task() {
        let task = Uuid::new_v4();
        let nonce = branch_transient_nonce(task);
        assert_eq!(nonce, branch_transient_nonce(task));
        assert_ne!(nonce, branch_transient_nonce(Uuid::new_v4()));
        assert_eq!(nonce.get_version_num(), 5);
        assert_eq!(nonce.get_variant(), uuid::Variant::RFC4122);
        assert_ne!(nonce, task);
        // 重新打开同一状态目录后，原任务仍能恢复出同一个临时目录名。
        let (temp, storage) = private_state();
        storage.transient(nonce).unwrap();
        let reopened = Storage::open(temp.path()).unwrap();
        assert!(
            reopened
                .transient_path(branch_transient_nonce(task))
                .is_dir()
        );
        assert!(
            reopened
                .clear_transient(branch_transient_nonce(task))
                .is_ok()
        );
        assert!(!reopened.transient_path(nonce).exists());
    }

    #[tokio::test(start_paused = true)]
    async fn branch_preflight_cancels_immediately_and_shares_the_overall_deadline() {
        // 1) preflight 期间取消立即返回 Cancelled。
        let (cancel_tx, cancel_rx) = tokio::sync::oneshot::channel::<()>();
        let run_deadline = tokio::time::Instant::now() + drive::BRANCHES_LIMIT;
        let running = tokio::spawn(run_branch_preflight(
            std::future::pending::<std::result::Result<(), &str>>(),
            async {
                let _ = cancel_rx.await;
            },
            || error(CallCode::Cancelled, ""),
            run_deadline,
        ));
        tokio::task::yield_now().await;
        assert!(!running.is_finished());
        cancel_tx.send(()).unwrap();
        let cancelled = running.await.unwrap().unwrap_err();
        assert!(matches!(cancelled.code, CallCode::Cancelled));

        // 2) preflight 单步受 min(15s, 剩余预算) 约束。
        let short_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        let short = tokio::spawn(run_branch_preflight(
            std::future::pending::<std::result::Result<(), &str>>(),
            std::future::pending(),
            || error(CallCode::Cancelled, ""),
            short_deadline,
        ));
        tokio::task::yield_now().await;
        tokio::time::advance(Duration::from_secs(4)).await;
        tokio::task::yield_now().await;
        assert!(!short.is_finished());
        tokio::time::advance(Duration::from_secs(1)).await;
        let failure = short.await.unwrap().unwrap_err();
        assert!(matches!(failure.code, CallCode::Unavailable));
        assert!(failure.message.starts_with("[STEAM_BRANCH_LIST_TIMEOUT]"));

        let long_deadline = tokio::time::Instant::now() + drive::BRANCHES_LIMIT;
        let capped = tokio::spawn(run_branch_preflight(
            std::future::pending::<std::result::Result<(), &str>>(),
            std::future::pending(),
            || error(CallCode::Cancelled, ""),
            long_deadline,
        ));
        tokio::task::yield_now().await;
        tokio::time::advance(BRANCHES_PREFLIGHT_LIMIT - Duration::from_secs(1)).await;
        tokio::task::yield_now().await;
        assert!(!capped.is_finished());
        tokio::time::advance(Duration::from_secs(1)).await;
        let failure = capped.await.unwrap().unwrap_err();
        assert!(matches!(failure.code, CallCode::Unavailable));
        assert!(failure.message.starts_with("[STEAM_BRANCH_LIST_TIMEOUT]"));

        // 3) 预检消耗 10 秒后，准备、启动与读取只能使用 run_deadline 之内的剩余 65 秒预算。
        let start = tokio::time::Instant::now();
        let budget = drive::BranchBudget::for_branches(start);
        let preflight_cost = Duration::from_secs(10);
        let preflight = tokio::spawn(run_branch_preflight(
            async move {
                tokio::time::sleep(preflight_cost).await;
                Ok::<_, &str>(())
            },
            std::future::pending(),
            || error(CallCode::Cancelled, ""),
            budget.run_deadline(),
        ));
        tokio::task::yield_now().await;
        tokio::time::advance(preflight_cost).await;
        assert!(preflight.await.unwrap().is_ok());

        let remaining = budget.run_deadline() - tokio::time::Instant::now();
        assert_eq!(
            remaining,
            drive::BRANCHES_LIMIT - drive::BRANCHES_STOP_RESERVE - preflight_cost
        );
        let inspect = tokio::spawn(drive::until_interrupted(
            std::future::pending::<()>(),
            std::future::pending(),
            budget.run_deadline(),
        ));
        tokio::task::yield_now().await;
        tokio::time::advance(remaining - Duration::from_secs(1)).await;
        tokio::task::yield_now().await;
        assert!(!inspect.is_finished());
        tokio::time::advance(Duration::from_secs(1)).await;
        assert_eq!(
            inspect.await.unwrap(),
            drive::Progress::Interrupted(drive::Interrupt::Expired)
        );
        assert_eq!(
            tokio::time::Instant::now() - start,
            drive::BRANCHES_LIMIT - drive::BRANCHES_STOP_RESERVE
        );
        // 停机预留恰好覆盖到总预算终点。
        assert_eq!(
            budget.stop_deadline(tokio::time::Instant::now()) - start,
            drive::BRANCHES_LIMIT
        );
    }

    #[tokio::test]
    async fn only_linux_install_runs_two_helpers_and_cleans_between_them() {
        let (_temp, storage) = private_state();
        let app = steamcmd::app_id("2394010").unwrap();
        for layout in [
            None,
            Some(DirectoryLayout::Legacy),
            Some(DirectoryLayout::Root),
        ] {
            for action in [
                Action::Install,
                Action::Update,
                Action::Validate,
                Action::Reinstall,
            ] {
                let task = Uuid::new_v4();
                let mut stages = Vec::new();
                let mut last = None::<PathBuf>;
                let result = download_stages(
                    &storage,
                    task,
                    None,
                    action,
                    app,
                    layout,
                    None,
                    |request, profile, verifying| {
                        assert!(request.validate() && request.account_id.is_none());
                        assert_eq!(request.task_id, task);
                        assert!(profile.is_dir() && profile.ends_with(request.nonce.to_string()));
                        assert!(last.as_ref().is_none_or(|path| !path.exists()));
                        last = Some(profile);
                        assert_eq!(verifying, !stages.is_empty());
                        assert_eq!(json!(request)["stage"]["prefetchAppInfo"], true);
                        assert_eq!(
                            json!(request)["stage"].get("directoryLayout"),
                            (layout == Some(DirectoryLayout::Root)).then_some(&json!("root"))
                        );
                        // 未指定分支时请求里没有该字段，旧 helper 0.2.8 仍能解析。
                        assert!(
                            serde_json::to_value(&request.stage)
                                .unwrap()
                                .get("branch")
                                .is_none()
                        );
                        let Stage::Download {
                            app_id, validate, ..
                        } = request.stage
                        else {
                            panic!()
                        };
                        assert_eq!(app_id, app);
                        stages.push(validate);
                        std::future::ready(Ok(()))
                    },
                    || Ok::<_, CallError>(()),
                )
                .await;
                assert!(result.is_ok());
                assert!(!last.unwrap().exists());
                match action {
                    Action::Install if layout.is_some() => assert_eq!(stages, [false, true]),
                    Action::Update => assert_eq!(stages, [false]),
                    _ => assert_eq!(stages, [true]),
                }
            }
        }
    }

    #[tokio::test]
    async fn every_download_stage_carries_the_same_requested_branch() {
        let (_temp, storage) = private_state();
        let app = steamcmd::app_id("2394010").unwrap();
        let target = if cfg!(windows) {
            Path::new(r"C:\Game Servers\server")
        } else {
            Path::new("/data/server")
        };
        for linux in [false, true] {
            for action in [
                Action::Install,
                Action::Update,
                Action::Validate,
                Action::Reinstall,
            ] {
                let mut stages = Vec::new();
                let validated = Cell::new(None);
                let result = download_stages(
                    &storage,
                    Uuid::new_v4(),
                    None,
                    action,
                    app,
                    linux.then_some(DirectoryLayout::Legacy),
                    Some("beta-1.2_pre".into()),
                    |request, profile, verifying| {
                        assert!(request.validate() && profile.is_dir());
                        assert_eq!(verifying, !stages.is_empty());
                        let Stage::Download {
                            validate, branch, ..
                        } = request.stage.clone()
                        else {
                            panic!("下载阶段必须带上请求的分支")
                        };
                        assert_eq!(branch.as_deref(), Some("beta-1.2_pre"));
                        let args = request.stage.args(Some(target), None).unwrap();
                        let update = args.iter().position(|arg| arg == "+app_update").unwrap();
                        assert_eq!(
                            &args[update + 1..update + 4],
                            &["2394010", "-beta", "beta-1.2_pre"]
                        );
                        assert_eq!(args.iter().any(|arg| arg == "validate"), validate);
                        stages.push(validate);
                        validated.set(Some(validate));
                        std::future::ready(Ok::<_, CallError>(()))
                    },
                    || Ok::<_, CallError>(validated.get().expect("下载结束后才核验")),
                )
                .await;
                let expected: Vec<bool> = match action {
                    Action::Install if linux => vec![false, true],
                    Action::Update => vec![false],
                    _ => vec![true],
                };
                assert!(result.is_ok_and(|last| last == *expected.last().unwrap()));
                assert_eq!(stages, expected);
            }
        }
    }

    #[tokio::test]
    async fn either_stage_stops_on_failure_cancellation_or_unknown_without_replay() {
        let (_temp, storage) = private_state();
        let app = steamcmd::app_id("2394010").unwrap();
        for fail_at in [1, 2] {
            for code in [
                CallCode::Unavailable,
                CallCode::Cancelled,
                CallCode::OutcomeUnknown,
            ] {
                // 下载本身失败：只有停机未确认才保留匿名 transient。
                let mut profiles = Vec::new();
                let result = download_stages(
                    &storage,
                    Uuid::new_v4(),
                    None,
                    Action::Install,
                    app,
                    Some(DirectoryLayout::Root),
                    None,
                    |_, profile, _| {
                        profiles.push(profile);
                        std::future::ready(if profiles.len() == fail_at {
                            Err(error(code, "阶段未完成"))
                        } else {
                            Ok(())
                        })
                    },
                    || Ok::<(), _>(()),
                )
                .await;
                assert_eq!(profiles.len(), fail_at);
                assert_eq!(
                    std::mem::discriminant(&result.unwrap_err().code),
                    std::mem::discriminant(&code)
                );
                assert_eq!(
                    profiles.last().unwrap().exists(),
                    matches!(code, CallCode::OutcomeUnknown)
                );

                // 下载已确认退出后核验失败：结论原样返回且不进入下一阶段；
                // 匿名 transient 已随下载收尾清理，不因核验结果未知而泄漏。
                let mut profiles = Vec::new();
                let checks = Cell::new(0);
                let result = download_stages(
                    &storage,
                    Uuid::new_v4(),
                    None,
                    Action::Install,
                    app,
                    Some(DirectoryLayout::Root),
                    None,
                    |_, profile, _| {
                        assert!(profile.is_dir());
                        profiles.push(profile);
                        std::future::ready(Ok(()))
                    },
                    || {
                        checks.set(checks.get() + 1);
                        if checks.get() == fail_at {
                            Err(error(code, "安装核验未通过"))
                        } else {
                            Ok(())
                        }
                    },
                )
                .await;
                assert_eq!(checks.get(), fail_at, "核验失败后不得进入下一阶段");
                assert_eq!(profiles.len(), fail_at);
                assert_eq!(
                    std::mem::discriminant(&result.unwrap_err().code),
                    std::mem::discriminant(&code)
                );
                assert!(profiles.iter().all(|profile| !profile.exists()));
            }
        }
    }

    /// 真实的部署目录与清单路径；`verify_install` 按 Linux 容器布局到 `server` 下读取清单。
    fn installed_game(app_id: &str) -> (tempfile::TempDir, Scope, DirectoryProof, PathBuf) {
        let temp = tempfile::tempdir().unwrap();
        let scope = Scope::capture(temp.path()).unwrap();
        let proof = host_directory_proof(scope.path()).unwrap();
        let game_dir = if cfg!(target_os = "linux") {
            scope.path().join("server")
        } else {
            scope.path().to_owned()
        };
        let manifests = game_dir.join("steamapps");
        std::fs::create_dir_all(&manifests).unwrap();
        (
            temp,
            scope,
            proof,
            manifests.join(format!("appmanifest_{app_id}.acf")),
        )
    }

    /// 模拟已确认退出的 SteamCMD 下载步骤：只记录本次调用的运行目录并报告成功。
    fn confirmed_download(
        profiles: &'_ mut Vec<PathBuf>,
    ) -> impl FnMut(RunRequest, PathBuf, bool) -> std::future::Ready<Result<()>> + '_ {
        move |_, profile, _: bool| {
            assert!(profile.is_dir());
            profiles.push(profile);
            std::future::ready(Ok(()))
        }
    }

    #[tokio::test]
    async fn corrupt_manifest_reports_unknown_without_leaking_the_anonymous_transient() {
        let (_state, storage) = private_state();
        let app = steamcmd::app_id("896660").unwrap();
        let (_temp, scope, proof, manifest) = installed_game("896660");
        let game = Game {
            action: Action::Install,
            app_id: "896660".into(),
            directory: scope.path().to_owned(),
            directory_layout: DirectoryLayout::Legacy,
            instance_id: None,
            revision: None,
            confirm_reinstall: false,
            branch: Some("public".into()),
        };
        const OBJECT_BETA_KEY: &str =
            r#""AppState" { "appid" "896660" "UserConfig" { "BetaKey" {} } }"#;
        // 下载已确认退出；坏清单或错置清单均不得触发下一阶段。
        for (broken, branch) in [
            r#""AppState" { "appid" "896660" "UserConfig" "" }"#,
            OBJECT_BETA_KEY,
            r#""AppState" { "appid" "896661" }"#,
            r#""AppState" {}"#,
            r#""AppState" { "app\id" "896660" }"#,
        ]
        .into_iter()
        .flat_map(|broken| [(broken, None), (broken, Some("public"))])
        {
            let mut game = game.clone();
            game.branch = branch.map(str::to_owned);
            std::fs::write(&manifest, broken).unwrap();
            let mut profiles = Vec::new();
            let result = download_stages(
                &storage,
                Uuid::new_v4(),
                None,
                Action::Install,
                app,
                Some(game.directory_layout),
                game.branch.clone(),
                confirmed_download(&mut profiles),
                || verify_install(&scope, &game, &proof),
            )
            .await;
            let failure = result.unwrap_err();
            assert!(failure.message.contains("安装清单"), "{}", failure.message);
            assert!(
                matches!(failure.code, CallCode::OutcomeUnknown),
                "{:?}",
                failure.code
            );
            // 核验未通过：不进入验证阶段；下载已确认退出，匿名 transient 照常清理。
            assert_eq!(profiles.len(), 1, "核验失败后不得进入下一阶段");
            assert!(
                !profiles[0].exists(),
                "下载已确认退出，匿名 transient 不得因核验结果未知而保留"
            );
        }

        // 对照：目标清单合法且缺省 BetaKey，显式 public 通过，两个阶段各自清理匿名 transient。
        std::fs::write(&manifest, r#""AppState" { "appid" "896660" }"#).unwrap();
        let mut profiles = Vec::new();
        let installed = download_stages(
            &storage,
            Uuid::new_v4(),
            None,
            Action::Install,
            app,
            Some(game.directory_layout),
            Some("public".into()),
            confirmed_download(&mut profiles),
            || verify_install(&scope, &game, &proof),
        )
        .await;
        assert_eq!(installed.ok().as_deref(), Some("public"));
        assert_eq!(profiles.len(), 2);
        assert!(profiles.iter().all(|profile| !profile.exists()));

        // 账号部署的核验未知同样止于本阶段；账号 profile 不是匿名 transient，不得清理。
        std::fs::write(&manifest, OBJECT_BETA_KEY).unwrap();
        let account_id = Uuid::new_v4();
        let lease = storage.lock_account(account_id).unwrap();
        lease.prepare().unwrap();
        let account = (
            lease,
            Account {
                account_id,
                login_name: "fixture".into(),
                authenticated_at_ms: 1,
            },
        );
        let mut profiles = Vec::new();
        let result = download_stages(
            &storage,
            Uuid::new_v4(),
            Some(&account),
            Action::Install,
            app,
            Some(game.directory_layout),
            Some("public".into()),
            confirmed_download(&mut profiles),
            || verify_install(&scope, &game, &proof),
        )
        .await;
        assert!(matches!(result.unwrap_err().code, CallCode::OutcomeUnknown));
        assert_eq!(
            profiles.len(),
            1,
            "账号部署的核验失败后同样不得进入下一阶段"
        );
        assert_eq!(profiles[0], account.0.runtime);
        assert!(account.0.runtime.is_dir());
    }

    #[tokio::test]
    async fn verification_keeps_the_bound_cache_exclusive_against_account_deletion() {
        let (_temp, storage) = private_state();
        let account_id = Uuid::new_v4();
        let lease = storage.lock_account(account_id).unwrap();
        lease.prepare().unwrap();
        let account = (
            lease,
            Account {
                account_id,
                login_name: "fixture".into(),
                authenticated_at_ms: 1,
            },
        );
        let app = steamcmd::app_id("2394010").unwrap();
        let verifying = std::cell::Cell::new(false);
        let deployment = async {
            let result = download_stages(
                &storage,
                Uuid::new_v4(),
                Some(&account),
                Action::Install,
                app,
                Some(DirectoryLayout::Root),
                Some("beta".into()),
                |request, profile, second| {
                    assert_eq!(request.account_id, Some(account_id));
                    assert_eq!(request.login_name.as_deref(), Some("fixture"));
                    assert_eq!(json!(request)["stage"]["branch"], "beta");
                    assert_eq!(profile, account.0.runtime);
                    verifying.set(second);
                    async move {
                        if second {
                            tokio::task::yield_now().await;
                        }
                        Ok(())
                    }
                },
                || Ok::<_, CallError>(()),
            )
            .await;
            drop(account);
            result
        };
        let delete = async {
            assert!(verifying.get());
            assert!(storage.lock_account(account_id).is_err());
        };
        let (result, ()) = tokio::join!(biased; deployment, delete);
        assert!(result.is_ok());
        assert!(storage.lock_account(account_id).unwrap().runtime.is_dir());
    }

    #[test]
    fn access_denied_is_distinct_from_a_missing_directory() {
        use std::io::{Error, ErrorKind};
        let cause = anyhow::Error::new(Error::from(ErrorKind::PermissionDenied))
            .context("解析目标目录失败");
        let denied = directory_error("解析", cause);
        assert!(denied.message.starts_with("[STEAM_DIRECTORY_DENIED]"));
        let missing = directory_error("读取", Error::from(ErrorKind::NotFound));
        assert!(!missing.message.contains("STEAM_DIRECTORY_DENIED"));
    }

    #[test]
    fn reinstall_requires_explicit_confirmation_and_existing_instance_revision() {
        let directory = if cfg!(windows) {
            PathBuf::from(r"C:\Games\steam")
        } else {
            PathBuf::from("/srv/steam")
        };
        let mut game = Game {
            action: Action::Reinstall,
            app_id: "232250".into(),
            directory,
            directory_layout: DirectoryLayout::Legacy,
            instance_id: Some(Uuid::new_v4()),
            revision: Some("1".into()),
            confirm_reinstall: false,
            branch: None,
        };
        assert!(game.validate().is_err());
        game.confirm_reinstall = true;
        assert!(game.validate().is_ok());
        game.revision = Some("0".into());
        assert!(game.validate().is_err());
        game.revision = None;
        game.instance_id = None;
        game.action = Action::Install;
        game.confirm_reinstall = false;
        assert!(game.validate().is_ok());
        game.app_id = "1 +quit".into();
        assert!(game.validate().is_err());
    }

    #[test]
    fn game_branch_is_optional_and_rejects_steamcmd_switches() {
        let directory = if cfg!(windows) {
            PathBuf::from(r"C:\Games\steam")
        } else {
            PathBuf::from("/srv/steam")
        };
        let mut wire = json!({"action":"install","appId":"232250","directory":directory});
        for omitted in [None, Some(json!(null))] {
            if let Some(branch) = omitted {
                wire["branch"] = branch;
            }
            let game: Game = serde_json::from_value(wire.clone()).unwrap();
            assert!(game.branch.is_none());
            assert!(game.validate().is_ok());
            let Stage::Download { branch, .. } = game.action.downloads(
                steamcmd::app_id(&game.app_id).unwrap(),
                game.branch.clone(),
                game.directory_layout,
            ) else {
                panic!()
            };
            assert!(branch.is_none());
        }
        for branch in ["public", "beta", "previous-1.2_build"] {
            wire["branch"] = branch.into();
            let game: Game = serde_json::from_value(wire.clone()).unwrap();
            assert!(game.validate().is_ok(), "{branch}");
        }
        for branch in ["-beta", "+quit", "a b", "", "分支", &"x".repeat(65)] {
            wire["branch"] = branch.into();
            let game: Game = serde_json::from_value(wire.clone()).unwrap();
            assert!(game.validate().is_err(), "{branch:?}");
        }
        wire["branch"] = 7.into();
        assert!(serde_json::from_value::<Game>(wire).is_err());
    }
}

fn now_ms() -> Result<i64> {
    i64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(unavailable)?
            .as_millis(),
    )
    .map_err(unavailable)
}
