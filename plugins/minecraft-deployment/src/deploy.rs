use crate::{
    archive::{self, JarKind},
    catalog::{Catalog, PaperArtifact, Plan, REQUIREMENT, VanillaVersion},
    config::Config,
    docker, installer,
    java::{self, Runtime},
    mirror::Mirror,
    model::{Core, DeploymentRequest, RuntimeSelection, error, invalid},
    net::{self, Downloaded, Expected, Publish},
    paths,
    state::{Artifact, Eula, Properties, Record, Status, Store, now_ms},
};
use gsm_network_sdk::NetworkClient;
use gsm_plugin_sdk::{CallCode, CallError, TaskContext, TaskProgress};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    io::Read,
    path::{Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use uuid::Uuid;

pub(crate) async fn run(
    store: &Store,
    config: &Config,
    request: DeploymentRequest,
    context: &TaskContext,
) -> Result<Value, CallError> {
    request.validate()?;
    if request.runtime.is_some() && !request.accept_eula {
        return Err(invalid("须明确接受 Minecraft EULA 才能提交受管部署"));
    }
    phase(context, "checking").await;
    let target = paths::prepare(&request.directory, store.data_root())?;
    let _lock = store.lock(&target)?;
    let existing = store.record(&target)?;
    if let Some(record) = &existing {
        if record.core != request.core
            || record.minecraft_version != request.minecraft_version
            || record.runtime != request.runtime
            || ((request.runtime.is_none() || request.build.is_some())
                && record.build != request.build)
        {
            return Err(invalid(format!(
                "目录 {} 已有 {} {} 的部署记录；同一目录不能混用不同核心、版本、构建或运行环境",
                target.display(),
                record.core.label(),
                record.minecraft_version
            )));
        }
        let verified = verify_artifact(&target, &record.artifact);
        if !verified && !directory_empty(&target)? {
            return Err(invalid(
                "部署产物与记录不符且目录非空；已保留现有文件，请核对后改用空目录重试",
            ));
        }
        if request.runtime.is_none()
            && record.status == Status::Deployed
            && record.eula == Eula::Accepted
            && record.template.is_some()
            && verified
        {
            phase(context, "completed").await;
            return deployment_output(record, true, "record");
        }
    } else if !directory_empty(&target)? {
        return Err(invalid(format!(
            "目标目录 {} 非空且没有本插件的部署记录；为避免覆盖已有世界或配置，未开始部署",
            target.display()
        )));
    }

    let client = NetworkClient::new(context);
    let catalog = Catalog::new(&client, store, config);

    phase(context, "resolving").await;
    checked(context)?;
    let previous = existing.as_ref().map(|record| &record.artifact);
    let (prepared, runtime, build) = if let Some(selection) = &request.runtime {
        let plan = catalog
            .plan(
                request.core,
                &request.minecraft_version,
                request.build.as_deref(),
            )
            .await?;
        let build = plan.build();
        if existing
            .as_ref()
            .is_some_and(|record| record.build != build)
        {
            return Err(invalid(
                "目录中的原构建与当前解析结果不同；请显式选择原构建或使用空目录",
            ));
        }
        let major = plan
            .major()
            .ok_or_else(|| error(CallCode::Unavailable, REQUIREMENT))?;
        checked(context)?;
        phase(context, "preparingJava").await;
        let binding = match selection {
            RuntimeSelection::ManagedJdk { environment_id } => {
                if crate::service::managed_status(context).await["ready"] != true {
                    return Err(error(CallCode::Unavailable, java::JDK_UNAVAILABLE));
                }
                Binding::Managed(
                    java::Managed::verify(store.node_state(), *environment_id, major, context)
                        .await?,
                )
            }
            RuntimeSelection::Image {
                engine_id,
                expected_image_id,
            } => Binding::Image(docker::Image {
                engine_id,
                expected_image_id,
                major,
            }),
        };
        phase(context, "downloading").await;
        checked(context)?;
        let is_installer = matches!(plan, Plan::Fabric(..) | Plan::Forge(..));
        let prior_verified = previous.is_some_and(|artifact| verify_artifact(&target, artifact));
        if let Binding::Image(image) = &binding
            && (!is_installer || prior_verified)
        {
            image
                .run(
                    store,
                    &target,
                    json!({"kind":"probe"}),
                    Duration::from_secs(30),
                    context,
                )
                .await?;
            store.clear_staging(docker::task_id(context)?)?;
        }
        let prepared = match &plan {
            Plan::Vanilla(version) => {
                vanilla(
                    &client, &catalog, &target, &request, version, previous, context,
                )
                .await?
            }
            Plan::Paper(artifact) => {
                paper(
                    &client, &catalog, &target, &request, artifact, previous, context,
                )
                .await?
            }
            Plan::Fabric(..) | Plan::Forge(..) => match previous.filter(|_| prior_verified) {
                Some(artifact) => Prepared {
                    artifact: artifact.clone(),
                    args: artifact_arguments(&artifact.file),
                    notes: vec!["复用本次运行环境下已校验的服务端产物".into()],
                },
                None => {
                    modern_install(
                        &client, store, config, &target, &request, &plan, &binding, context,
                    )
                    .await?
                }
            },
        };
        checked(context)?;
        // 让守卫活到真正的安装器完成并已核对产物，不能在启动前释放。
        let runtime = match &binding {
            Binding::Managed(_) => Runtime {
                program: "java".into(),
                major,
                source: "managedJdk",
            },
            Binding::Image(_) => Runtime {
                program: format!("java{major}").into(),
                major,
                source: "image",
            },
        };
        drop(binding);
        (prepared, runtime, build)
    } else {
        let mut version = catalog.vanilla(&request.minecraft_version).await?;
        if request.core == Core::Paper {
            version.java_major = crate::catalog::paper_java_major(&request.minecraft_version)
                .ok_or_else(|| error(CallCode::Unavailable, REQUIREMENT))?;
        }
        java::check_required(version.java_major)?;
        let runtime = java::ensure(
            &client,
            store,
            request.java_path.as_deref(),
            config.java_path.as_deref(),
            version.java_major,
            context,
        )
        .await?;
        phase(context, "downloading").await;
        checked(context)?;
        let prepared = match request.core {
            Core::Bedrock => {
                return Err(invalid("Bedrock 部署须使用 bedrock.submit 提交"));
            }
            Core::Vanilla => {
                vanilla(
                    &client, &catalog, &target, &request, &version, previous, context,
                )
                .await?
            }
            Core::Paper => {
                let artifact = catalog
                    .paper_artifact(&request.minecraft_version, request.build.as_deref())
                    .await?;
                paper(
                    &client, &catalog, &target, &request, &artifact, previous, context,
                )
                .await?
            }
            Core::Fabric => {
                fabric(
                    &client, store, config, &catalog, &target, &request, previous, &runtime,
                    context,
                )
                .await?
            }
            Core::Forge => {
                forge(
                    &client, store, config, &catalog, &target, &request, previous, &runtime,
                    context,
                )
                .await?
            }
        };
        (prepared, runtime, request.build.clone())
    };

    let mut record = Record {
        directory: target.clone(),
        core: request.core,
        minecraft_version: request.minecraft_version.clone(),
        build,
        runtime: request.runtime.clone(),
        launch: None,
        java_major: runtime.major,
        java_program: runtime.program.clone(),
        artifact: prepared.artifact.clone(),
        status: Status::AwaitingEula,
        eula: Eula::Pending,
        server_properties: Properties::Pending,
        template: None,
        notes: prepared.notes.clone(),
        updated_at_ms: now_ms(),
        task_id: context.task_id.clone(),
    };

    if !request.accept_eula {
        store.save(&record)?;
        return Ok(json!({
            "status": "eulaRequired",
            "directory": target,
            "core": record.core,
            "minecraftVersion": record.minecraft_version,
            "build": record.build,
            "artifact": record.artifact,
            "eulaRequired": true,
            "eulaFile": target.join("eula.txt"),
            "message": "未写入 eula.txt。同意 Minecraft EULA（https://aka.ms/MinecraftEULA）后，用 acceptEula=true 重试同一目录即可继续，已下载的产物会复用。",
            "attribution": crate::mirror::ATTRIBUTION,
        }));
    }

    phase(context, "writingConfiguration").await;
    checked(context)?;
    write_file(&target.join("eula.txt"), EULA_CONTENT.as_bytes())?;
    record.eula = Eula::Accepted;
    let properties = target.join("server.properties");
    if std::fs::symlink_metadata(&properties)
        .is_ok_and(|meta| meta.is_file() && !paths::redirected(&meta))
    {
        record.server_properties = Properties::Preserved;
    } else {
        write_file(
            &properties,
            request.server_options().properties().as_bytes(),
        )?;
        record.server_properties = Properties::Written;
    }
    let name = request
        .instance_name
        .clone()
        .unwrap_or_else(|| default_instance_name(&request));
    let mut arguments = request.memory.arguments();
    arguments.extend(prepared.args.clone());
    let mut template = instance_template(&name, &runtime.program, &arguments, &target);
    if let Some(selection) = &record.runtime {
        record.launch = Some(
            json!({"program":runtime.program,"args":arguments,"relativeArtifacts":[record.artifact.file]}),
        );
        match selection {
            RuntimeSelection::ManagedJdk { environment_id } => {
                template["input"]["config"]["environmentId"] = json!(environment_id);
            }
            RuntimeSelection::Image {
                engine_id,
                expected_image_id,
            } => {
                let argv: Vec<_> = std::iter::once(runtime.program.to_string_lossy().into_owned())
                    .chain(arguments)
                    .collect();
                template = json!({"provider":"process.docker","action":"instance.save","createIdRequired":true,"name":name,
                    "input": {"name":name,"expectedEngineId":engine_id,"expectedImageId":expected_image_id,
                        "config":{"mode":"docker","image":docker::IMAGE,"args":argv,"workingDir":"/data",
                            "mounts":[{"source":target,"target":"/data","readOnly":false}]}}});
            }
        }
    }
    record.status = Status::Deployed;
    record.template = Some(template);
    record.updated_at_ms = now_ms();
    store.save(&record)?;
    phase(context, "completed").await;
    deployment_output(&record, false, runtime.source)
}

const EULA_CONTENT: &str = "# Generated by GSM minecraft.deployment\r\n# 将 eula 改为 true 表示你同意 Minecraft EULA：https://aka.ms/MinecraftEULA\r\neula=true\r\n";

struct Prepared {
    artifact: Artifact,
    args: Vec<String>,
    notes: Vec<String>,
}

async fn vanilla(
    client: &NetworkClient,
    catalog: &Catalog<'_>,
    target: &Path,
    request: &DeploymentRequest,
    version: &VanillaVersion,
    previous: Option<&Artifact>,
    context: &TaskContext,
) -> Result<Prepared, CallError> {
    let file = "server.jar".to_owned();
    let destination = target.join(&file);
    if let Some(previous) = previous
        && previous.file == file
        && verify_artifact(target, previous)
    {
        phase(context, "verifying").await;
        return Ok(Prepared {
            artifact: previous.clone(),
            args: vec!["-jar".into(), file, "nogui".into()],
            notes: vec!["复用目标目录中已校验的服务端文件".to_owned()],
        });
    }
    let expected = Expected::Sha1(&version.server.sha1);
    let (downloaded, url, source, note) = fetch_core(
        client,
        catalog.mirror(),
        Core::Vanilla,
        &request.minecraft_version,
        &version.server.url,
        "mojang",
        expected,
        &destination,
        previous.filter(|artifact| artifact.file == file),
        context,
    )
    .await?;
    phase(context, "verifying").await;
    let mut notes = Vec::new();
    if let Some(note) = note {
        notes.push(note);
    }
    Ok(Prepared {
        artifact: artifact(&file, url, downloaded, source),
        args: vec!["-jar".into(), file, "nogui".into()],
        notes,
    })
}

async fn paper(
    client: &NetworkClient,
    catalog: &Catalog<'_>,
    target: &Path,
    request: &DeploymentRequest,
    paper: &PaperArtifact,
    previous: Option<&Artifact>,
    context: &TaskContext,
) -> Result<Prepared, CallError> {
    let destination = target.join(&paper.file);
    if let Some(previous) = previous
        && previous.file == paper.file
        && verify_artifact(target, previous)
    {
        phase(context, "verifying").await;
        return Ok(Prepared {
            artifact: previous.clone(),
            args: vec!["-jar".into(), paper.file.clone(), "nogui".into()],
            notes: vec!["复用目标目录中已校验的 Paper 构建文件".to_owned()],
        });
    }
    let expected = Expected::Sha256(&paper.sha256);
    let (downloaded, url, source, note) = fetch_core(
        client,
        catalog.mirror(),
        Core::Paper,
        &request.minecraft_version,
        &paper.url,
        "papermc",
        expected,
        &destination,
        previous.filter(|artifact| artifact.file == paper.file),
        context,
    )
    .await?;
    phase(context, "verifying").await;
    let mut notes = vec![
        "Paper 首次启动可能需要联网补全原版服务端文件；启动失败时请检查实例日志中的下载错误"
            .to_owned(),
    ];
    if let Some(note) = note {
        notes.push(note);
    }
    Ok(Prepared {
        artifact: artifact(&paper.file, url, downloaded, source),
        args: vec!["-jar".into(), paper.file.clone(), "nogui".into()],
        notes,
    })
}

enum Binding<'a> {
    Managed(java::Managed),
    Image(docker::Image<'a>),
}

#[allow(clippy::too_many_arguments)]
async fn modern_install(
    client: &NetworkClient,
    store: &Store,
    config: &Config,
    target: &Path,
    request: &DeploymentRequest,
    plan: &Plan,
    binding: &Binding<'_>,
    context: &TaskContext,
) -> Result<Prepared, CallError> {
    let task = docker::task_id(context)?;
    let path = store.staging(task)?.join("installer.jar");
    let limit = installer_limit(config);
    let phase_spec = match plan {
        Plan::Fabric(plan, _) => {
            let url = &plan.installer_url;
            let sha =
                net::get_text(client, &format!("{url}.sha1"), "Fabric 安装器摘要获取").await?;
            let sha = crate::catalog::dense_sha1(&sha)
                .ok_or_else(|| error(CallCode::Unavailable, REQUIREMENT))?;
            (
                url,
                sha,
                JarKind::FabricInstaller,
                json!({"kind":"fabric","minecraftVersion":request.minecraft_version,"loader":plan.loader}),
                vec![
                    "server".into(),
                    "-dir".into(),
                    target.to_string_lossy().into_owned(),
                    "-mcversion".into(),
                    request.minecraft_version.clone(),
                    "-loader".into(),
                    plan.loader.clone(),
                    "-downloadMinecraft".into(),
                ],
            )
        }
        Plan::Forge(plan, _) => {
            let mut args = vec!["--installServer".into()];
            // 旧安装器只从当前工作目录安装，传入目标路径会被当成多余参数拒绝。
            if !plan.legacy_installer {
                args.push(target.to_string_lossy().into_owned());
            }
            (
                &plan.installer_url,
                plan.installer_sha1
                    .clone()
                    .ok_or_else(|| error(CallCode::Unavailable, REQUIREMENT))?,
                JarKind::ForgeInstaller,
                json!({"kind":"forge"}),
                args,
            )
        }
        _ => unreachable!(),
    };
    let (url, sha, kind, stage, args) = phase_spec;
    net::download(
        client,
        url,
        &path,
        Expected::Sha1(&sha),
        Publish::ReplacePrivate,
        context,
    )
    .await?;
    if !archive::inspect_jar(&path).is_ok_and(|found| found == kind) {
        return Err(error(
            CallCode::Unavailable,
            "[MC_HELPER_FAILED] 官方安装器文件用途不匹配；未执行，请核对来源后重试",
        ));
    }
    phase(context, "installing").await;
    let result = match binding {
        Binding::Image(image) => image.run(store, target, stage, limit, context).await,
        Binding::Managed(managed) => {
            let java = &managed.java;
            let argv: Vec<_> = ["-jar".into(), path.to_string_lossy().into_owned()]
                .into_iter()
                .chain(args)
                .collect();
            let log = store.log_path(&format!("minecraft-installer-{task}.log"))?;
            match installer::run(
                &java.program("java"),
                Some(java),
                &argv,
                target,
                limit,
                &log,
                context,
            )
            .await
            {
                Ok(outcome) if outcome.exit == 0 => Ok(()),
                Ok(outcome) => Err(error(
                    CallCode::Unavailable,
                    format!(
                        "[MC_HELPER_FAILED] Minecraft 安装器退出码 {}；保留部署目录，请核对原任务和节点安装日志",
                        outcome.exit
                    ),
                )),
                Err(failure) => Err(failure),
            }
        }
    };
    if !matches!(&result, Err(failure) if matches!(failure.code, CallCode::OutcomeUnknown)) {
        store.clear_staging(task)?;
    }
    result?;
    phase(context, "verifying").await;
    checked(context)?;
    let file = match plan {
        Plan::Fabric(..) => find_fabric_launcher(target)?,
        Plan::Forge(plan, _) => forge_installed_file(target, &plan.tag)?.ok_or_else(|| {
            error(
                CallCode::Unavailable,
                "Forge 安装完成后没有与所选构建匹配的参数文件或服务端 JAR；未发布启动预设",
            )
        })?,
        _ => unreachable!(),
    };
    let path = artifact_path(target, &file)
        .ok_or_else(|| invalid("启动产物路径不对应部署目录内的普通文件"))?;
    if request.core == Core::Fabric
        && !archive::inspect_jar(&path).is_ok_and(|kind| kind == JarKind::FabricLauncher)
    {
        return Err(error(
            CallCode::Unavailable,
            "Fabric 安装器未生成有效的启动 JAR；未发布启动预设",
        ));
    }
    let (size, digest) = hash_file(&path)?;
    if size == 0 {
        return Err(error(
            CallCode::Unavailable,
            "安装器生成了空启动产物；未发布启动预设",
        ));
    }
    Ok(Prepared {
        args: artifact_arguments(&file),
        artifact: Artifact {
            file,
            url: Some(url.clone()),
            sha1: None,
            sha256: Some(digest),
            size,
            source: if request.core == Core::Fabric {
                "fabric"
            } else {
                "forge"
            }
            .into(),
        },
        notes: vec!["已核对本次安装器生成的启动产物".into()],
    })
}

fn artifact_arguments(file: &str) -> Vec<String> {
    if file.ends_with("_args.txt") {
        vec![format!("@{file}"), "nogui".into()]
    } else {
        vec!["-jar".into(), file.into(), "nogui".into()]
    }
}

async fn fabric(
    client: &NetworkClient,
    store: &Store,
    config: &Config,
    catalog: &Catalog<'_>,
    target: &Path,
    request: &DeploymentRequest,
    previous: Option<&Artifact>,
    runtime: &Runtime,
    context: &TaskContext,
) -> Result<Prepared, CallError> {
    if let Some(previous) = previous
        && previous.file.starts_with("fabric-server-")
        && verify_artifact(target, previous)
    {
        return Ok(Prepared {
            artifact: previous.clone(),
            args: vec!["-jar".into(), previous.file.clone(), "nogui".into()],
            notes: vec!["复用已安装的 Fabric 服务端文件".to_owned()],
        });
    }
    let plan = catalog
        .fabric_plan(&request.minecraft_version, request.build.as_deref())
        .await?;
    let nonce = Uuid::new_v4();
    let _ = store.staging(nonce)?;
    let mut notes = Vec::new();
    let mut installer_path = None;
    match mirror_file(
        client,
        catalog,
        "fabric",
        &request.minecraft_version,
        store,
        nonce,
        context,
    )
    .await?
    {
        MirrorFetch::File {
            path,
            url,
            downloaded,
        } => match archive::inspect_jar(&path) {
            Ok(JarKind::FabricInstaller) => {
                notes.push(format!("Fabric 安装器来自 MSL 镜像：{url}"));
                installer_path = Some(path);
            }
            Ok(JarKind::FabricLauncher) if target.join("libraries").is_dir() => {
                let name = "fabric-server-launch.jar".to_owned();
                let destination = target.join(&name);
                copy_new(&path, &destination).map_err(|cause| {
                    error(
                        CallCode::Unavailable,
                        format!("写入 Fabric 启动核心失败：{cause}"),
                    )
                })?;
                store.clear_staging(nonce)?;
                return Ok(Prepared {
                    artifact: Artifact {
                        file: name.clone(),
                        url: Some(url),
                        sha1: Some(downloaded.sha1),
                        sha256: Some(downloaded.sha256),
                        size: downloaded.size,
                        source: "msl".into(),
                    },
                    args: vec!["-jar".into(), name, "nogui".into()],
                    notes: vec![
                        "Fabric 启动核心由 MSL 镜像提供，目标目录已有依赖目录 libraries".to_owned(),
                    ],
                });
            }
            Ok(kind) => notes.push(format!(
                "MSL 提供的文件是{}，不能直接作为 Fabric 安装器或启动核心；改用官方安装器",
                archive::jar_kind_label(kind)
            )),
            Err(_) => notes.push("MSL 提供的 Fabric 文件不是有效 JAR；改用官方安装器".to_owned()),
        },
        MirrorFetch::Unavailable { note } => notes.push(note),
    }
    let installer_path = match installer_path {
        Some(path) => path,
        None => {
            let path = store
                .staging(nonce)?
                .join(format!("fabric-installer-{}.jar", plan.installer_version));
            net::download(
                client,
                &plan.installer_url,
                &path,
                Expected::None,
                Publish::ReplacePrivate,
                context,
            )
            .await?;
            path
        }
    };
    phase(context, "installing").await;
    let log = store.log_path(&format!(
        "fabric-{}-{}.log",
        request.minecraft_version, nonce
    ))?;
    let args = vec![
        "-jar".to_owned(),
        installer_path.to_string_lossy().into_owned(),
        "server".to_owned(),
        "-dir".to_owned(),
        target.to_string_lossy().into_owned(),
        "-mcversion".to_owned(),
        request.minecraft_version.clone(),
        "-loader".to_owned(),
        plan.loader.clone(),
        "-downloadMinecraft".to_owned(),
    ];
    let outcome = installer::run(
        &runtime.program,
        None,
        &args,
        target,
        installer_limit(config),
        &log,
        context,
    )
    .await?;
    if outcome.exit != 0 {
        let _ = store.clear_staging(nonce);
        return Err(error(
            CallCode::Unavailable,
            format!(
                "Fabric 安装器以退出码 {} 结束；保留目标目录与日志 {}，请核对后重试",
                outcome.exit,
                log.display()
            ),
        ));
    }
    phase(context, "verifying").await;
    let launch = find_fabric_launcher(target)?;
    let (size, sha256) = hash_file(&target.join(&launch))?;
    store.clear_staging(nonce)?;
    Ok(Prepared {
        artifact: Artifact {
            file: launch.clone(),
            url: Some(plan.installer_url),
            sha1: None,
            sha256: Some(sha256),
            size,
            source: "fabric".into(),
        },
        args: vec!["-jar".into(), launch, "nogui".into()],
        notes: {
            notes.push(format!("Fabric loader {} 已由安装器生成", plan.loader));
            notes.push(format!("安装日志：{}", log.display()));
            notes
        },
    })
}

async fn forge(
    client: &NetworkClient,
    store: &Store,
    config: &Config,
    catalog: &Catalog<'_>,
    target: &Path,
    request: &DeploymentRequest,
    previous: Option<&Artifact>,
    runtime: &Runtime,
    context: &TaskContext,
) -> Result<Prepared, CallError> {
    if let Some(previous) = previous
        && verify_artifact(target, previous)
        && (previous.file.ends_with("_args.txt") || previous.file.starts_with("forge-"))
    {
        let args = if previous.file.ends_with("_args.txt") {
            vec![format!("@{}", previous.file), "nogui".to_owned()]
        } else {
            vec!["-jar".to_owned(), previous.file.clone(), "nogui".to_owned()]
        };
        return Ok(Prepared {
            artifact: previous.clone(),
            args,
            notes: vec!["复用已安装的 Forge 文件".to_owned()],
        });
    }
    let plan = catalog
        .forge_plan(&request.minecraft_version, request.build.as_deref())
        .await?;
    let nonce = Uuid::new_v4();
    let _ = store.staging(nonce)?;
    let mut notes = Vec::new();
    let mut installer_path = None;
    match mirror_file(
        client,
        catalog,
        "forge",
        &request.minecraft_version,
        store,
        nonce,
        context,
    )
    .await?
    {
        MirrorFetch::File {
            path,
            url,
            downloaded,
        } => match archive::inspect_jar(&path) {
            Ok(JarKind::ForgeInstaller)
                if forge_matches(plan.installer_sha1.as_deref(), &downloaded.sha1) =>
            {
                notes.push(format!("Forge 安装器来自 MSL 镜像：{url}"));
                installer_path = Some(path);
            }
            Ok(JarKind::ForgeInstaller) => notes.push(
                "无法用所选 Forge 构建的官方摘要确认镜像安装器；改用对应版本的官方安装器"
                    .to_owned(),
            ),
            Ok(JarKind::ForgeServer) if target.join("libraries").is_dir() => {
                let name = format!("forge-{}.jar", plan.tag);
                let destination = target.join(&name);
                copy_new(&path, &destination).map_err(|cause| {
                    error(
                        CallCode::Unavailable,
                        format!("写入 Forge 服务端核心失败：{cause}"),
                    )
                })?;
                store.clear_staging(nonce)?;
                return Ok(Prepared {
                    artifact: Artifact {
                        file: name.clone(),
                        url: Some(url),
                        sha1: Some(downloaded.sha1),
                        sha256: Some(downloaded.sha256),
                        size: downloaded.size,
                        source: "msl".into(),
                    },
                    args: vec!["-jar".into(), name, "nogui".into()],
                    notes: vec![
                        "Forge 服务端核心由 MSL 镜像提供，目标目录已有依赖目录 libraries"
                            .to_owned(),
                    ],
                });
            }
            Ok(kind) => notes.push(format!(
                "MSL 提供的文件是{}，不能直接作为 Forge 安装器或服务端核心；改用官方安装器",
                archive::jar_kind_label(kind)
            )),
            Err(_) => notes.push("MSL 提供的 Forge 文件不是有效 JAR；改用官方安装器".to_owned()),
        },
        MirrorFetch::Unavailable { note } => notes.push(note),
    }
    let installer_path = match installer_path {
        Some(path) => path,
        None => {
            let path = store
                .staging(nonce)?
                .join(format!("forge-{}-installer.jar", plan.tag));
            let expected = match plan.installer_sha1.as_deref() {
                Some(sha1) => Expected::Sha1(sha1),
                None => Expected::None,
            };
            net::download(
                client,
                &plan.installer_url,
                &path,
                expected,
                Publish::ReplacePrivate,
                context,
            )
            .await?;
            path
        }
    };
    phase(context, "installing").await;
    let log = store.log_path(&format!(
        "forge-{}-{}.log",
        request.minecraft_version, nonce
    ))?;
    let mut args = vec![
        "-jar".to_owned(),
        installer_path.to_string_lossy().into_owned(),
        "--installServer".to_owned(),
    ];
    if !plan.legacy_installer {
        args.push(target.to_string_lossy().into_owned());
    }
    let outcome = installer::run(
        &runtime.program,
        None,
        &args,
        target,
        installer_limit(config),
        &log,
        context,
    )
    .await?;
    if outcome.exit != 0 {
        let _ = store.clear_staging(nonce);
        return Err(error(
            CallCode::Unavailable,
            format!(
                "Forge 安装器以退出码 {} 结束；保留目标目录与日志 {}，请核对后重试",
                outcome.exit,
                log.display()
            ),
        ));
    }
    phase(context, "verifying").await;
    let relative = forge_args(&plan.tag);
    let (artifact, arguments) = if target.join(&relative).is_file() {
        let (size, sha256) = hash_file(&target.join(&relative))?;
        (
            Artifact {
                file: relative.clone(),
                url: Some(plan.installer_url.clone()),
                sha1: None,
                sha256: Some(sha256),
                size,
                source: "forge".into(),
            },
            vec![format!("@{relative}"), "nogui".to_owned()],
        )
    } else {
        // 枚举所有 forge-*.jar 候选文件
        let mut candidates = Vec::new();
        let entries = std::fs::read_dir(target)
            .map_err(|cause| error(CallCode::Unavailable, format!("读取目标目录失败：{cause}")))?;
        for entry in entries {
            let entry = entry.map_err(|cause| {
                error(CallCode::Unavailable, format!("读取目标目录失败：{cause}"))
            })?;
            let name = entry.file_name().to_string_lossy().into_owned();
            if !name.starts_with("forge-") || !name.ends_with(".jar") {
                continue;
            }
            if !entry
                .file_type()
                .map(|kind| kind.is_file())
                .unwrap_or(false)
            {
                continue;
            }
            let modified = entry
                .metadata()
                .and_then(|meta| meta.modified())
                .unwrap_or(UNIX_EPOCH);
            candidates.push((name, modified));
        }

        if candidates.is_empty() {
            let _ = store.clear_staging(nonce);
            return Err(error(
                CallCode::Unavailable,
                format!(
                    "Forge 安装器已结束，但目标目录缺少 libraries/net/minecraftforge/forge/{}/{{win,unix}}_args.txt；尝试查找 forge-*.jar 文件但无候选；保留目录与日志 {}",
                    plan.tag,
                    log.display()
                ),
            ));
        }

        // 排序：优先包含 plan.tag 的，其次按修改时间降序
        candidates.sort_by(|a, b| {
            let a_contains_tag = a.0.contains(&plan.tag);
            let b_contains_tag = b.0.contains(&plan.tag);
            match (a_contains_tag, b_contains_tag) {
                (true, false) => std::cmp::Ordering::Less,
                (false, true) => std::cmp::Ordering::Greater,
                _ => b.1.cmp(&a.1),
            }
        });

        let selected = candidates[0].0.clone();
        if candidates.len() > 1 {
            let candidate_names: Vec<_> =
                candidates.iter().map(|(name, _)| name.as_str()).collect();
            notes.push(format!(
                "找到 {} 个 Forge 候选文件：{}；选择了 {}",
                candidates.len(),
                candidate_names.join(", "),
                selected
            ));
        }

        let selected_path = target.join(&selected);
        let (size, sha256) = hash_file(&selected_path)?;
        (
            Artifact {
                file: selected.clone(),
                url: Some(plan.installer_url.clone()),
                sha1: None,
                sha256: Some(sha256),
                size,
                source: "forge".into(),
            },
            vec!["-jar".to_owned(), selected, "nogui".to_owned()],
        )
    };
    store.clear_staging(nonce)?;
    Ok(Prepared {
        artifact,
        args: arguments,
        notes: {
            notes.push(format!("Forge {} 已通过安装器安装", plan.tag));
            notes.push(format!("安装日志：{}", log.display()));
            notes
        },
    })
}

#[allow(clippy::too_many_arguments)]
async fn fetch_core(
    client: &NetworkClient,
    mirror: &Mirror<'_>,
    core: Core,
    minecraft_version: &str,
    official_url: &str,
    official_source: &str,
    expected: Expected<'_>,
    destination: &Path,
    previous: Option<&Artifact>,
    context: &TaskContext,
) -> Result<(Downloaded, String, String, Option<String>), CallError> {
    let server = match core {
        Core::Vanilla => "vanilla",
        Core::Paper => "paper",
        Core::Fabric => "fabric",
        Core::Forge => "forge",
        Core::Bedrock => "bedrock",
    };
    let mut notes = None;
    if let Some(previous) = previous
        && let Some(url) = previous.url.as_deref()
    {
        let result =
            net::fetch_verified(client, url, destination, expected, u64::MAX, context).await;
        if let Some(downloaded) = core_candidate(result, destination, |failure| {
            notes = Some(format!(
                "上次记录的下载地址已失效（{}），重新解析来源",
                failure.message
            ));
        })? {
            return Ok((
                downloaded,
                url.to_owned(),
                previous.source.clone(),
                Some("复用上次部署记录的下载地址".to_owned()),
            ));
        }
    }
    match mirror.address(server, minecraft_version).await {
        Ok(address) => {
            if let Some(sha256) = address.sha256.as_deref()
                && !mirror_consistent(expected, sha256)
            {
                notes =
                    Some("MSL 镜像返回的 SHA-256 与官方构建摘要不一致，已回退官方来源".to_owned());
            } else {
                let result = net::fetch_verified(
                    client,
                    &address.url,
                    destination,
                    expected,
                    u64::MAX,
                    context,
                )
                .await;
                if let Some(downloaded) = core_candidate(result, destination, |failure| {
                    notes = Some(format!(
                        "MSL 镜像下载失败（{}），已回退官方来源",
                        failure.message
                    ));
                })? {
                    return Ok((downloaded, address.url, "msl".into(), notes));
                }
            }
        }
        Err(failure) => {
            notes = Some(format!(
                "MSL 镜像地址不可用（{}），已回退官方来源",
                failure.message
            ));
        }
    }
    let downloaded = net::download(
        client,
        official_url,
        destination,
        expected,
        Publish::ServerJar,
        context,
    )
    .await?;
    Ok((
        downloaded,
        official_url.to_owned(),
        official_source.to_owned(),
        notes,
    ))
}

// 只对获取或校验阶段的可重试错误切换来源；本地提交失败与上游无关。
pub(crate) fn core_candidate(
    result: Result<net::Verified, CallError>,
    destination: &Path,
    fallback: impl FnOnce(CallError),
) -> Result<Option<Downloaded>, CallError> {
    match result {
        Ok(file) => file.publish(destination, Publish::ServerJar).map(Some),
        Err(failure) if retryable(&failure) => {
            fallback(failure);
            Ok(None)
        }
        Err(failure) => Err(failure),
    }
}

enum MirrorFetch {
    File {
        path: PathBuf,
        url: String,
        downloaded: Downloaded,
    },
    Unavailable {
        note: String,
    },
}

/// 先无条件从 MSL 镜像取该版本文件，再由调用方按 JAR 类型识别用途；
/// 识别不了时调用方回退官方安装器，不猜测文件用途。
async fn mirror_file(
    client: &NetworkClient,
    catalog: &Catalog<'_>,
    server: &str,
    minecraft_version: &str,
    store: &Store,
    nonce: Uuid,
    context: &TaskContext,
) -> Result<MirrorFetch, CallError> {
    let address = match catalog.mirror().address(server, minecraft_version).await {
        Ok(address) => address,
        Err(failure) => {
            return Ok(MirrorFetch::Unavailable {
                note: format!("MSL 镜像地址不可用（{}），改用官方安装器", failure.message),
            });
        }
    };
    let path = store.staging(nonce)?.join(file_name(&address.url));
    let expected = match address.sha256.as_deref() {
        Some(sha256) => Expected::Sha256(sha256),
        None => Expected::None,
    };
    match net::download(
        client,
        &address.url,
        &path,
        expected,
        Publish::ReplacePrivate,
        context,
    )
    .await
    {
        Ok(downloaded) => Ok(MirrorFetch::File {
            path,
            url: address.url,
            downloaded,
        }),
        Err(failure) if retryable(&failure) => Ok(MirrorFetch::Unavailable {
            note: format!("MSL 镜像下载失败（{}），改用官方安装器", failure.message),
        }),
        Err(failure) => Err(failure),
    }
}

fn file_name(url: &str) -> String {
    let candidate = url
        .split(['?', '#'])
        .next()
        .unwrap_or_default()
        .rsplit('/')
        .next()
        .unwrap_or_default();
    let acceptable = candidate.len() <= 128
        && candidate.to_ascii_lowercase().ends_with(".jar")
        && candidate
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'));
    if acceptable {
        candidate.to_owned()
    } else {
        "msl-core.jar".to_owned()
    }
}

fn mirror_consistent(expected: Expected<'_>, mirror_sha256: &str) -> bool {
    match expected {
        Expected::Sha256(official) => official.trim().eq_ignore_ascii_case(mirror_sha256),
        _ => true,
    }
}

fn retryable(failure: &CallError) -> bool {
    !matches!(failure.code, CallCode::Cancelled | CallCode::OutcomeUnknown)
}

fn artifact(file: &str, url: String, downloaded: Downloaded, source: String) -> Artifact {
    Artifact {
        file: file.to_owned(),
        url: Some(url),
        sha1: Some(downloaded.sha1),
        sha256: Some(downloaded.sha256),
        size: downloaded.size,
        source,
    }
}

fn installer_limit(config: &Config) -> Duration {
    Duration::from_secs(config.installer_timeout_minutes * 60)
}

fn default_instance_name(request: &DeploymentRequest) -> String {
    format!(
        "Minecraft {} ({})",
        request.minecraft_version,
        request.core.label()
    )
}

fn forge_matches(expected: Option<&str>, actual: &str) -> bool {
    expected.is_some_and(|sha1| sha1.eq_ignore_ascii_case(actual))
}

fn forge_args(tag: &str) -> String {
    let flavor = if cfg!(windows) { "win" } else { "unix" };
    format!("libraries/net/minecraftforge/forge/{tag}/{flavor}_args.txt")
}

fn forge_installed_file(target: &Path, tag: &str) -> Result<Option<String>, CallError> {
    let args = forge_args(tag);
    if artifact_path(target, &args).is_some() {
        return Ok(Some(args));
    }
    for name in [
        format!("forge-{tag}.jar"),
        format!("forge-{tag}-universal.jar"),
    ] {
        if artifact_path(target, &name).is_some() {
            return Ok(Some(name));
        }
    }
    // 旧安装器生成 forge-<构建>-universal.jar 或 minecraftforge-universal-<构建>.jar，
    // 文件名不与新版的参数文件或主 JAR 相同。
    let mut newest: Option<(SystemTime, String)> = None;
    let entries = std::fs::read_dir(target)
        .map_err(|cause| error(CallCode::Unavailable, format!("读取目标目录失败：{cause}")))?;
    for entry in entries {
        let entry = entry
            .map_err(|cause| error(CallCode::Unavailable, format!("读取目标目录失败：{cause}")))?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if !name.ends_with(".jar") || !name.contains(tag) || name.contains("installer") {
            continue;
        }
        if artifact_path(target, &name).is_none() {
            continue;
        }
        let modified = entry
            .metadata()
            .and_then(|meta| meta.modified())
            .unwrap_or(UNIX_EPOCH);
        if newest.as_ref().is_none_or(|(at, _)| modified > *at) {
            newest = Some((modified, name));
        }
    }
    Ok(newest.map(|(_, name)| name))
}

fn find_fabric_launcher(target: &Path) -> Result<String, CallError> {
    let mut newest: Option<(SystemTime, String)> = None;
    let entries = std::fs::read_dir(target)
        .map_err(|cause| error(CallCode::Unavailable, format!("读取目标目录失败：{cause}")))?;
    for entry in entries {
        let entry = entry
            .map_err(|cause| error(CallCode::Unavailable, format!("读取目标目录失败：{cause}")))?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if !name.starts_with("fabric-server-") || !name.ends_with(".jar") {
            continue;
        }
        if !entry
            .file_type()
            .map(|kind| kind.is_file())
            .unwrap_or(false)
        {
            continue;
        }
        let modified = entry
            .metadata()
            .and_then(|meta| meta.modified())
            .unwrap_or(UNIX_EPOCH);
        if newest
            .as_ref()
            .map(|(at, _)| modified >= *at)
            .unwrap_or(true)
        {
            newest = Some((modified, name));
        }
    }
    newest.map(|(_, name)| name).ok_or_else(|| {
        error(
            CallCode::Unavailable,
            "Fabric 安装器已结束，但目标目录没有 fabric-server-*.jar；未猜测启动文件",
        )
    })
}

fn hash_file(path: &Path) -> Result<(u64, String), CallError> {
    let mut file = std::fs::File::open(path).map_err(|cause| {
        error(
            CallCode::Unavailable,
            format!("读取 {} 失败：{cause}", path.display()),
        )
    })?;
    let mut hasher = Sha256::new();
    let mut size = 0u64;
    let mut buffer = vec![0u8; 64 * 1024];
    loop {
        let read = file.read(&mut buffer).map_err(|cause| {
            error(
                CallCode::Unavailable,
                format!("读取 {} 失败：{cause}", path.display()),
            )
        })?;
        if read == 0 {
            break;
        }
        size += read as u64;
        hasher.update(&buffer[..read]);
    }
    Ok((size, hex::encode(hasher.finalize())))
}

fn copy_new(source: &Path, destination: &Path) -> std::io::Result<()> {
    #[cfg(target_os = "linux")]
    if net::container() {
        use std::os::unix::fs::OpenOptionsExt;
        let mut input = std::fs::File::options()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(source)?;
        let parent = destination
            .parent()
            .ok_or_else(|| std::io::Error::other("服务端 JAR 缺少父目录"))?;
        let mut staged = net::stage_in(parent)?;
        std::io::copy(&mut input, staged.as_file_mut())?;
        staged.as_file().sync_all()?;
        return net::commit_download(staged, destination, Publish::ServerJar);
    }
    let mut input = std::fs::File::open(source)?;
    let mut output = std::fs::File::create_new(destination)?;
    std::io::copy(&mut input, &mut output)?;
    output.sync_all()
}

fn write_file(path: &Path, bytes: &[u8]) -> Result<(), CallError> {
    let mut file = match std::fs::File::create_new(path) {
        Ok(file) => file,
        Err(cause) if cause.kind() == std::io::ErrorKind::AlreadyExists => {
            if std::fs::symlink_metadata(path).is_ok_and(|meta| {
                meta.is_file() && !paths::redirected(&meta) && meta.len() == bytes.len() as u64
            }) && std::fs::read(path).is_ok_and(|existing| existing == bytes)
            {
                return Ok(());
            }
            return Err(invalid(format!(
                "配置文件 {} 已存在且不能确认内容一致；未覆盖，请核对后重试",
                path.display()
            )));
        }
        Err(cause) => {
            return Err(error(
                CallCode::Unavailable,
                format!("写入 {} 失败：{cause}", path.display()),
            ));
        }
    };
    use std::io::Write;
    file.write_all(bytes).map_err(|cause| {
        error(
            CallCode::Unavailable,
            format!("写入 {} 失败：{cause}", path.display()),
        )
    })?;
    file.sync_all().map_err(|cause| {
        error(
            CallCode::Unavailable,
            format!("写入 {} 失败：{cause}", path.display()),
        )
    })
}

/// 重试复用前重新计算摘要，避免把上次中断留下的半成品当成已完成产物。
pub(crate) fn verify_artifact(target: &Path, artifact: &Artifact) -> bool {
    let Some(path) = artifact_path(target, &artifact.file) else {
        return false;
    };
    let Ok(meta) = std::fs::symlink_metadata(&path) else {
        return false;
    };
    if !meta.is_file() || paths::redirected(&meta) {
        return false;
    }
    if artifact.size > 0 && meta.len() != artifact.size {
        return false;
    }
    match hash_file(&path) {
        Ok((size, sha256)) => {
            if artifact.size > 0 && size != artifact.size {
                return false;
            }
            artifact
                .sha256
                .as_deref()
                .is_none_or(|expected| expected.eq_ignore_ascii_case(&sha256))
        }
        Err(_) => false,
    }
}

fn artifact_path(target: &Path, relative: &str) -> Option<PathBuf> {
    if relative.is_empty() || relative.contains(['\\', ':', '\0']) {
        return None;
    }
    let mut parts = Path::new(relative).components().peekable();
    let mut path = target.to_owned();
    while let Some(std::path::Component::Normal(part)) = parts.next() {
        path.push(part);
        let meta = std::fs::symlink_metadata(&path).ok()?;
        if paths::redirected(&meta) {
            return None;
        }
        if parts.peek().is_none() {
            return meta.is_file().then_some(path);
        }
        if !meta.is_dir() {
            return None;
        }
    }
    None
}

fn directory_empty(target: &Path) -> Result<bool, CallError> {
    let entries = std::fs::read_dir(target).map_err(|cause| {
        error(
            CallCode::Unavailable,
            format!("读取目标目录 {} 失败：{cause}", target.display()),
        )
    })?;
    for entry in entries {
        let entry = entry.map_err(|cause| {
            error(
                CallCode::Unavailable,
                format!("读取目标目录 {} 失败：{cause}", target.display()),
            )
        })?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with(".gsm-minecraft-") {
            continue;
        }
        return Ok(false);
    }
    Ok(true)
}

fn instance_template(name: &str, program: &Path, args: &[String], cwd: &Path) -> Value {
    json!({
        "provider": "process.native",
        "action": "instance.save",
        "createIdRequired": true,
        "name": name,
        "input": {
            "name": name,
            "config": {
                "mode": "native",
                "program": program.to_string_lossy(),
                "args": args,
                "cwd": cwd.to_string_lossy(),
                "managedStdin": true,
                "recordLogs": true
            }
        }
    })
}

fn deployment_output(record: &Record, reused: bool, java_source: &str) -> Result<Value, CallError> {
    let server_properties = match record.server_properties {
        Properties::Written => json!({"written": true, "preserved": false}),
        Properties::Preserved => json!({"written": false, "preserved": true}),
        Properties::Pending => json!({"written": false, "preserved": false}),
    };
    let mut output = json!({
        "status": "deployed",
        "reused": reused,
        "core": record.core,
        "minecraftVersion": record.minecraft_version,
        "build": record.build,
        "directory": record.directory,
        "artifact": record.artifact,
        "java": {
            "program": record.java_program,
            "major": record.java_major,
            "source": java_source,
        },
        "eula": {
            "written": record.eula == Eula::Accepted,
            "file": record.directory.join("eula.txt"),
        },
        "serverProperties": server_properties,
        "instanceTemplate": record.template,
        "notes": record.notes,
        "attribution": crate::mirror::ATTRIBUTION,
        "home": crate::mirror::HOME,
    });
    if let Some(binding) = &record.runtime {
        output["runtime"] = json!(binding);
        output["launch"] = json!(record.launch);
    }
    Ok(output)
}

pub(crate) async fn phase(context: &TaskContext, name: &str) {
    if let Some(task_id) = context.task_id.as_ref() {
        let _ = context
            .tasks
            .report_progress(
                task_id,
                TaskProgress {
                    phase: name.to_owned(),
                    bytes_transferred: 0,
                    total_bytes: None,
                    bytes_per_second: None,
                },
            )
            .await;
    }
}

fn checked(context: &TaskContext) -> Result<(), CallError> {
    if context.is_cancellation_requested() {
        return Err(context.complete_cancelled());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn template_uses_fixed_process_native_fields() {
        let template = instance_template(
            "Minecraft 1.21.4 (原版)",
            Path::new(if cfg!(windows) {
                r"C:\jre\bin\java.exe"
            } else {
                "/jre/bin/java"
            }),
            &[
                "-Xms1024M".into(),
                "-Xmx2048M".into(),
                "-jar".into(),
                "server.jar".into(),
                "nogui".into(),
            ],
            Path::new(if cfg!(windows) {
                r"D:\servers\mc"
            } else {
                "/srv/mc"
            }),
        );
        assert_eq!(template["provider"], json!("process.native"));
        assert_eq!(template["action"], json!("instance.save"));
        assert_eq!(template["createIdRequired"], json!(true));
        assert!(
            template["input"]["config"]["args"]
                .as_array()
                .unwrap()
                .contains(&json!("nogui"))
        );
        assert!(
            template["input"]["config"]["managedStdin"]
                .as_bool()
                .unwrap()
        );
    }

    #[test]
    fn forge_args_match_platform_and_mirror_matches_build() {
        let args = forge_args("1.20.1-47.2.0");
        assert!(args.starts_with("libraries/net/minecraftforge/forge/1.20.1-47.2.0/"));
        #[cfg(windows)]
        assert!(args.ends_with("/win_args.txt"));
        #[cfg(unix)]
        assert!(args.ends_with("/unix_args.txt"));
        assert!(!forge_matches(None, "abc"));
        assert!(!forge_matches(Some("def"), "abc"));
        assert!(forge_matches(Some("ABC"), "abc"));
    }

    #[test]
    fn installed_forge_files_accept_modern_args_and_legacy_universal_jar() {
        let temp = tempfile::tempdir().unwrap();
        let target = temp.path();
        std::fs::write(
            target.join("forge-1.7.10-10.13.4.1614-1.7.10-universal.jar"),
            b"x",
        )
        .unwrap();
        assert_eq!(
            forge_installed_file(target, "1.7.10-10.13.4.1614-1.7.10")
                .unwrap_or_else(|failure| panic!("{}", failure.message)),
            Some("forge-1.7.10-10.13.4.1614-1.7.10-universal.jar".into())
        );
        assert_eq!(
            forge_installed_file(target, "1.7.10-10.13.4.1558-1.7.10")
                .unwrap_or_else(|failure| panic!("{}", failure.message)),
            None
        );
        std::fs::write(
            target.join("minecraftforge-universal-1.6.4-9.11.1.1345.jar"),
            b"x",
        )
        .unwrap();
        std::fs::write(target.join("minecraft_server.1.6.4.jar"), b"x").unwrap();
        assert_eq!(
            forge_installed_file(target, "1.6.4-9.11.1.1345")
                .unwrap_or_else(|failure| panic!("{}", failure.message)),
            Some("minecraftforge-universal-1.6.4-9.11.1.1345.jar".into())
        );
        let args = forge_args("1.21.1-52.1.22");
        let path = target.join(&args);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, b"args").unwrap();
        assert_eq!(
            forge_installed_file(target, "1.21.1-52.1.22")
                .unwrap_or_else(|failure| panic!("{}", failure.message)),
            Some(args)
        );
    }

    #[test]
    fn retries_never_truncate_existing_files_or_link_targets() {
        let temp = tempfile::tempdir().unwrap();
        let original = temp.path().join("original");
        let path = temp.path().join("eula.txt");
        std::fs::write(&original, b"keep").unwrap();
        std::fs::hard_link(&original, &path).unwrap();
        assert!(write_file(&path, EULA_CONTENT.as_bytes()).is_err());
        let fresh = temp.path().join("fresh");
        assert!(write_file(&fresh, EULA_CONTENT.as_bytes()).is_ok());
        assert!(write_file(&fresh, EULA_CONTENT.as_bytes()).is_ok());
        assert!(copy_new(&fresh, &path).is_err());
        assert!(copy_new(&fresh, &temp.path().join("copy")).is_ok());
        assert_eq!(std::fs::read(original).unwrap(), b"keep");
    }

    #[test]
    fn directory_scan_ignores_staging_leftovers() {
        let temp = tempfile::tempdir().unwrap();
        assert!(
            directory_empty(temp.path()).unwrap_or_else(|failure| panic!("{}", failure.message))
        );
        std::fs::write(temp.path().join(".gsm-minecraft-abc"), b"x").unwrap();
        assert!(
            directory_empty(temp.path()).unwrap_or_else(|failure| panic!("{}", failure.message))
        );
        std::fs::write(temp.path().join("server.jar"), b"x").unwrap();
        assert!(
            !directory_empty(temp.path()).unwrap_or_else(|failure| panic!("{}", failure.message))
        );
    }
}
