use crate::{
    accounts::{Account, BoundLogin, LoginChoice},
    challenge::Broker,
    drive::{self, error},
    steamcmd::{self, Action},
    storage::{AccountLease, DeploymentReceipt, Storage},
};
use gsm_file_access::{DirectoryProof, clear_host_directory, host_directory_proof};
#[cfg(target_os = "linux")]
use gsm_plugin_sdk::TaskState;
use gsm_plugin_sdk::{BridgeCapability, BridgeMessage, CallCode, CallError, TaskContext};
use gsm_steam_maintenance::{
    Lease, Scope, Store,
    protocol::{self, CheckRequest, RunRequest, Stage},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    num::NonZeroU32,
    path::{Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use uuid::Uuid;

#[cfg(target_os = "linux")]
use crate::linux::Run;
#[cfg(windows)]
use crate::windows::Run;

pub(crate) type Result<T> = std::result::Result<T, CallError>;

pub(crate) struct Service {
    pub(crate) storage: Storage,
    pub(crate) broker: Broker,
    state: PathBuf,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct Environment {
    pub(crate) steamcmd_directory: Option<PathBuf>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct AuthRequest {
    pub(crate) environment: Environment,
    pub(crate) login_name: String,
    pub(crate) account_id: Option<Uuid>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct Game {
    pub(crate) action: Action,
    pub(crate) app_id: String,
    pub(crate) directory: PathBuf,
    pub(crate) instance_id: Option<Uuid>,
    pub(crate) revision: Option<String>,
    #[serde(default)]
    pub(crate) confirm_reinstall: bool,
}

impl Game {
    pub(crate) fn validate(&self) -> Result<()> {
        let create = self.action == Action::Install;
        let instance = self.instance_id.is_some_and(|id| !id.is_nil());
        let revision = self.revision.as_deref().is_some_and(|value| {
            value
                .parse::<u64>()
                .is_ok_and(|revision| revision != 0 && revision.to_string() == value)
        });
        if !self.directory.is_absolute()
            || steamcmd::app_id(&self.app_id).is_none()
            || (create && (self.instance_id.is_some() || self.revision.is_some()))
            || (!create && (!instance || !revision))
            || self.confirm_reinstall != (self.action == Action::Reinstall)
        {
            return Err(CallError::invalid(
                "Steam AppID、绝对路径、实例版本与部署动作不匹配",
            ));
        }
        Ok(())
    }
}

impl Service {
    pub(crate) fn open(state: PathBuf) -> anyhow::Result<Self> {
        let state = state.canonicalize()?;
        Ok(Self {
            storage: Storage::open(&state)?,
            broker: Broker::default(),
            state,
        })
    }

    pub(crate) async fn preflight(
        &self,
        environment: Environment,
        context: &TaskContext,
    ) -> Result<Value> {
        #[cfg(target_os = "linux")]
        {
            if environment.steamcmd_directory.is_some() {
                return Err(CallError::invalid(
                    "Linux Steam 部署只使用节点本地 Docker 镜像",
                ));
            }
            let image = crate::linux::preflight(&context.bridge)
                .await
                .map_err(unavailable)?;
            require_app_info(&image)?;
            let ready = image.get("imageId").and_then(Value::as_str).is_some();
            Ok(
                json!({"ready":ready, "platform":"linux", "image":image.get("image"), "imageId":image.get("imageId")}),
            )
        }
        #[cfg(windows)]
        {
            let _ = context;
            let tool = tool(&environment)?;
            let key = tool.probe_key().map_err(unavailable)?;
            let ready = self.storage.probe_matches(&key).map_err(unavailable)?;
            Ok(
                json!({"ready":ready, "platform":"windows", "probeRequired":!ready, "steamcmdDirectory":tool.directory()}),
            )
        }
    }

    pub(crate) async fn probe(
        &self,
        environment: Environment,
        context: &TaskContext,
    ) -> Result<Value> {
        let task = task_id(context)?;
        drive::phase(context, "probing").await;
        #[cfg(windows)]
        let original = tool(&environment)?.probe_key().map_err(unavailable)?;
        let nonce = Uuid::new_v4();
        let work_dir = self.storage.transient(nonce).map_err(unavailable)?;
        let run = start(
            context,
            &environment,
            RunRequest {
                task_id: task,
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
        #[cfg(windows)]
        {
            if tool(&environment)?.probe_key().map_err(unavailable)? != original {
                return Err(error(
                    CallCode::Unavailable,
                    "SteamCMD 探测期间工具已改变，请重新检查",
                ));
            }
            self.storage.probe_saved(&original).map_err(unavailable)?;
        }
        Ok(json!({"ready":true,"platform":std::env::consts::OS}))
    }

    pub(crate) async fn auth(&self, request: AuthRequest, context: &TaskContext) -> Result<Value> {
        let task = task_id(context)?;
        let accounts = self.storage.read().map_err(unavailable)?;
        let id = accounts
            .identify_login(&request.login_name, request.account_id)
            .map_err(|_| {
                CallError::invalid("Steam 登录名或原账号标识不符；已存在的账号请用原标识重新认证")
            })?;
        let account = self.storage.lock_account(id).map_err(unavailable)?;
        account_idle(context, id).await?;
        account.prepare().map_err(unavailable)?;
        let session = self
            .broker
            .begin(&task.to_string(), id)
            .map_err(|_| error(CallCode::Unavailable, "已经有正在进行的 Steam 认证"))?;
        for stage in [Stage::Login, Stage::VerifyLogin] {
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
                nonce,
                account_id: Some(id),
                login_name: Some(request.login_name.clone()),
                stage,
            };
            let run = start(
                context,
                &request.environment,
                launch,
                &account.runtime,
                None,
            )
            .await;
            let login = match run {
                Ok(mut run) => {
                    drive::authenticate(
                        &mut run,
                        (stage == Stage::Login).then_some(&session),
                        context,
                    )
                    .await
                }
                Err(failure) => Err(failure),
            };
            if let Err(failure) = login {
                if request.account_id.is_none() && !matches!(failure.code, CallCode::OutcomeUnknown)
                {
                    account.clear().map_err(unavailable)?;
                }
                return Err(failure);
            }
        }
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
        account_idle(context, id).await?;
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
        game.validate()?;
        let app = steamcmd::app_id(&game.app_id).expect("经过参数校验的 AppID");
        let account = self.resolve_login(login, context).await?;
        drive::phase(context, "checkingInstances").await;
        let mut scope = Scope::capture(&game.directory).map_err(|e| directory_error("解析", e))?;
        let private = Scope::capture(&self.state).map_err(unavailable)?;
        if scope.overlaps(&private) || scope.path().parent().is_none() {
            return Err(CallError::invalid(
                "游戏目录与节点私有状态重叠，或目标是卷根；不会启动部署",
            ));
        }
        #[cfg(windows)]
        if scope.overlaps(&Scope::capture(tool(&environment)?.directory()).map_err(unavailable)?) {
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
            check_providers(context, task, &game).await?;
            let stored = self.storage.deployment(scope.path()).map_err(unavailable)?;
            if game.action == Action::Install && stored.is_some() {
                return Err(error(
                    CallCode::Unavailable,
                    "该目录已有 Steam 部署回执；请核对原实例，不能再次首次部署",
                ));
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
                let expected = stored
                    .as_ref()
                    .filter(|record| record.app_id == game.app_id && record.proof == proof)
                    .ok_or_else(|| {
                        error(
                            CallCode::Unavailable,
                            "部署目录的来源、AppID 或原对象身份无法确认，未执行维护",
                        )
                    })?;
                expected.owns_all
            };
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
                            nonce: Uuid::new_v4(),
                            account_id: Some(details.account_id),
                            login_name: Some(details.login_name.clone()),
                            stage: Stage::VerifyLogin,
                        },
                        &lease.runtime,
                        None,
                    )
                    .await?;
                    drive::authenticate(&mut verify, None, context).await?;
                } else {
                    self.probe(environment.clone(), context).await?;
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
            cfg!(target_os = "linux"),
            |launch, profile, verifying| {
                let (environment, scope, game, proof) = (&environment, &scope, &game, &proof);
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
                    drive::download(&mut run, app, context, verifying).await?;
                    verify_install(scope, game, proof)
                }
            },
        )
        .await;
        let receipt = result.and_then(|()| {
            if context.is_cancellation_requested() {
                return Err(context.complete_cancelled());
            }
            self.storage
                .record_deployment(&DeploymentReceipt {
                    directory: scope.path().to_owned(),
                    proof,
                    app_id: game.app_id.clone(),
                    login,
                    owns_all,
                })
                .map_err(unknown_error)
        });
        if !unknown(&receipt) {
            maintenance
                .lock()
                .and_then(|mut guard| guard.release(task, &scope))
                .map_err(unknown_error)?;
        }
        receipt?;
        Ok(
            json!({"completed":true,"appId":game.app_id,"directory":scope.path(),"accountId":account_id}),
        )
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
                "auth.run" | "environment.probe" | "deployment.run"
            )
        {
            return Err(CallError::invalid("只能核对本插件结果未知的原 Steam 任务"));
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
        match tokio::time::timeout(Duration::from_secs(60), stream.recv()).await {
            Ok(Ok(Some(BridgeMessage::Event(event))))
                if event.get("type").and_then(Value::as_str) == Some("cleaned") =>
            {
                ()
            }
            Ok(Err(failure)) => return Err(unknown_error(failure)),
            _ => return Err(unknown_error("没有确认原 Steam helper 已清理")),
        }
        let book = Store::new(&self.state);
        let mut guard = book.lock().map_err(unknown_error)?;
        let original_lease = guard.get(original).cloned();
        if let Some(lease) = original_lease.as_ref() {
            guard
                .release(original, &lease.scope)
                .map_err(unknown_error)?;
        }
        Ok(
            json!({"originalTaskId":original,"helperCleaned":true,"leaseReleased":original_lease.is_some(),"originalOutcome":"outcomeUnknown"}),
        )
    }

    async fn resolve_login(
        &self,
        login: BoundLogin,
        context: &TaskContext,
    ) -> Result<Option<(AccountLease, Account)>> {
        let BoundLogin::Account { account_id } = login else {
            return Ok(None);
        };
        let lease = self.storage.lock_account(account_id).map_err(unavailable)?;
        account_idle(context, account_id).await?;
        let account = self.storage.cached(&lease).map_err(|_| {
            error(
                CallCode::Unavailable,
                "[STEAM_AUTH_REQUIRED] 原账号缓存不可用；请重新认证，不会自动改用其他账号",
            )
        })?;
        Ok(Some((lease, account)))
    }
}

async fn download_stages<F: Future<Output = Result<()>>>(
    storage: &Storage,
    task: Uuid,
    account: Option<&(AccountLease, Account)>,
    action: Action,
    app: NonZeroU32,
    linux: bool,
    mut execute: impl FnMut(RunRequest, PathBuf, bool) -> F,
) -> Result<()> {
    let stages = if linux && action == Action::Install {
        &[Action::Update, Action::Validate][..]
    } else {
        std::slice::from_ref(&action)
    };
    for (index, stage) in stages.iter().enumerate() {
        // 目录占用和账号租约属于整个任务，helper 与匿名缓存则按每次调用隔离。
        let nonce = Uuid::new_v4();
        let profile = match account {
            Some((guard, _)) => guard.runtime.clone(),
            None => storage.transient(nonce).map_err(unknown_error)?,
        };
        let launch = RunRequest {
            task_id: task,
            nonce,
            account_id: account.map(|(_, details)| details.account_id),
            login_name: account.map(|(_, details)| details.login_name.clone()),
            stage: stage.downloads(app),
        };
        let result = execute(launch, profile, index > 0).await;
        if account.is_none() && !unknown(&result) {
            storage.clear_transient(nonce).map_err(unknown_error)?;
        }
        result?;
    }
    Ok(())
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

fn verify_install(scope: &Scope, game: &Game, proof: &DirectoryProof) -> Result<()> {
    let current = Scope::capture(scope.path()).map_err(unknown_error)?;
    if !scope.matches_directory(&current)
        || host_directory_proof(scope.path()).map_err(unknown_error)? != *proof
    {
        return Err(error(
            CallCode::OutcomeUnknown,
            "SteamCMD 完成后目标目录身份已改变；请核对原任务",
        ));
    }
    let game_dir = if cfg!(target_os = "linux") {
        scope.path().join("server")
    } else {
        scope.path().to_owned()
    };
    let manifest = game_dir
        .join("steamapps")
        .join(format!("appmanifest_{}.acf", game.app_id));
    if !std::fs::symlink_metadata(manifest).is_ok_and(|meta| meta.is_file() && meta.len() > 0) {
        return Err(error(
            CallCode::OutcomeUnknown,
            "SteamCMD 已退出，但部署目录中未找到此 AppID 对应的安装清单；请核对，不要重复提交",
        ));
    }
    Ok(())
}

fn require_app_info(reply: &gsm_plugin_sdk::Object) -> Result<()> {
    if reply.get("prefetchAppInfo") != Some(&Value::Bool(true)) {
        return Err(unavailable(
            "Docker helper 未确认支持 Steam 应用配置预取；请将 process.docker 更新至 0.2.8 或更高版本后重试",
        ));
    }
    Ok(())
}

async fn check_providers(context: &TaskContext, task: Uuid, game: &Game) -> Result<()> {
    let owner = if cfg!(target_os = "linux") {
        protocol::DOCKER
    } else {
        protocol::NATIVE
    };
    let providers: &[&str] = if cfg!(target_os = "linux") {
        &[protocol::DOCKER, protocol::NATIVE]
    } else {
        &[protocol::NATIVE]
    };
    for provider in providers {
        let failure = || {
            unavailable(if *provider == protocol::NATIVE {
                "[STEAM_NATIVE_CHECK_FAILED] 原生实例停止状态或目录独占检查失败；请核对实例、工作目录及 Runner 版本后重试"
            } else {
                "[STEAM_DOCKER_CHECK_FAILED] Docker 实例停止状态或目录独占检查失败；请核对容器及数据挂载后重试"
            })
        };
        let owning_provider = *provider == owner;
        let request = CheckRequest {
            task_id: task,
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
        let parameters = json!(request).as_object().cloned().unwrap_or_default();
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
async fn account_idle(context: &TaskContext, account_id: Uuid) -> Result<()> {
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
            Ok(())
        }
        _ => Err(error(
            CallCode::Unavailable,
            "未确认该 Steam 账号无在途 helper；请先查询原任务",
        )),
    }
}

#[cfg(windows)]
async fn account_idle(_: &TaskContext, _: Uuid) -> Result<()> {
    Ok(())
}

#[cfg(windows)]
fn tool(environment: &Environment) -> Result<crate::windows::Tool> {
    let path = environment.steamcmd_directory.as_deref().ok_or_else(|| {
        error(
            CallCode::Unavailable,
            "节点尚未配置 Windows SteamCMD 安装目录",
        )
    })?;
    crate::windows::Tool::locate(path).map_err(unavailable)
}

async fn start(
    context: &TaskContext,
    environment: &Environment,
    request: RunRequest,
    profile: &Path,
    target: Option<&Path>,
) -> Result<Run> {
    if !request.validate() {
        return Err(CallError::invalid("SteamCMD 运行阶段和账号参数不匹配"));
    }
    #[cfg(windows)]
    {
        let _ = context;
        let target = match request.stage {
            Stage::Login | Stage::VerifyLogin => Some(profile),
            Stage::Probe | Stage::Download { .. } => target,
        }
        .map(crate::windows::tool_path);
        let args = request
            .stage
            .args(target.as_deref(), request.login_name.as_deref())
            .ok_or_else(|| CallError::invalid("SteamCMD 参数、路径或登录名无效"))?;
        tool(environment)?
            .run(request.nonce, profile, args)
            .map_err(|cause| {
                let code = cause.downcast_ref::<std::io::Error>().and_then(|e| e.raw_os_error());
                let reason = code.map(|code| format!("（系统错误 {code}）")).unwrap_or_default();
                unavailable(format!("[STEAM_START_FAILED] 无法启动节点私有 SteamCMD 会话{reason}；请检查工具、运行目录与控制台权限后重试"))
            })
    }
    #[cfg(target_os = "linux")]
    {
        let _ = (profile, target);
        if environment.steamcmd_directory.is_some() {
            return Err(CallError::invalid("Linux 节点不使用 Windows SteamCMD 目录"));
        }
        Run::start(&context.bridge, &request)
            .await
            .map_err(unknown_error)
    }
}

fn task_id(context: &TaskContext) -> Result<Uuid> {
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

    #[tokio::test]
    async fn only_linux_install_runs_two_helpers_and_cleans_between_them() {
        let (_temp, storage) = private_state();
        let app = steamcmd::app_id("2394010").unwrap();
        for linux in [false, true] {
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
                    linux,
                    |request, profile, verifying| {
                        assert!(request.validate() && request.account_id.is_none());
                        assert_eq!(request.task_id, task);
                        assert!(profile.is_dir() && profile.ends_with(request.nonce.to_string()));
                        assert!(last.as_ref().is_none_or(|path| !path.exists()));
                        last = Some(profile);
                        assert_eq!(verifying, !stages.is_empty());
                        assert_eq!(json!(request)["stage"]["prefetchAppInfo"], true);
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
                )
                .await;
                assert!(result.is_ok());
                assert!(!last.unwrap().exists());
                match action {
                    Action::Install if linux => assert_eq!(stages, [false, true]),
                    Action::Update => assert_eq!(stages, [false]),
                    _ => assert_eq!(stages, [true]),
                }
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
                let mut profiles = Vec::new();
                let result = download_stages(
                    &storage,
                    Uuid::new_v4(),
                    None,
                    Action::Install,
                    app,
                    true,
                    |_, profile, _| {
                        profiles.push(profile);
                        std::future::ready(if profiles.len() == fail_at {
                            Err(error(code, "阶段未完成"))
                        } else {
                            Ok(())
                        })
                    },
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
            }
        }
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
                true,
                |request, profile, second| {
                    assert_eq!(request.account_id, Some(account_id));
                    assert_eq!(request.login_name.as_deref(), Some("fixture"));
                    assert_eq!(profile, account.0.runtime);
                    verifying.set(second);
                    async move {
                        if second {
                            tokio::task::yield_now().await;
                        }
                        Ok(())
                    }
                },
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
            instance_id: Some(Uuid::new_v4()),
            revision: Some("1".into()),
            confirm_reinstall: false,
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
