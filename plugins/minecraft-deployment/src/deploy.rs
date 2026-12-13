use crate::{
    archive::{self, JarKind},
    catalog::{Catalog, VanillaVersion},
    config::Config,
    installer,
    java::{self, Runtime},
    mirror::Mirror,
    model::{Core, DeploymentRequest, error, invalid},
    net::{self, Downloaded, Expected},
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
    phase(context, "checking").await;
    let target = paths::prepare(&request.directory, store.data_root())?;
    let _lock = store.lock(&target)?;
    let existing = store.record(&target)?;
    if let Some(record) = &existing {
        if record.core != request.core
            || record.minecraft_version != request.minecraft_version
            || record.build != request.build
        {
            return Err(invalid(format!(
                "目录 {} 已有 {} {} 的部署记录；同一目录不能混用不同核心、版本或构建",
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
        if record.status == Status::Deployed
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
    let version = catalog.vanilla(&request.minecraft_version).await?;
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
    let previous = existing.as_ref().map(|record| &record.artifact);
    let prepared = match request.core {
        Core::Vanilla => {
            vanilla(
                &client, &catalog, &target, &request, &version, previous, context,
            )
            .await?
        }
        Core::Paper => paper(&client, &catalog, &target, &request, previous, context).await?,
        Core::Fabric => {
            fabric(
                &client, store, config, &catalog, &target, &request, previous, &runtime, context,
            )
            .await?
        }
        Core::Forge => {
            forge(
                &client, store, config, &catalog, &target, &request, previous, &runtime, context,
            )
            .await?
        }
    };

    let mut record = Record {
        directory: target.clone(),
        core: request.core,
        minecraft_version: request.minecraft_version.clone(),
        build: request.build.clone(),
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
    let template = instance_template(&name, &runtime.program, &arguments, &target);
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
    previous: Option<&Artifact>,
    context: &TaskContext,
) -> Result<Prepared, CallError> {
    let paper = catalog
        .paper_artifact(&request.minecraft_version, request.build.as_deref())
        .await?;
    let destination = target.join(&paper.file);
    if let Some(previous) = previous
        && previous.file == paper.file
        && verify_artifact(target, previous)
    {
        phase(context, "verifying").await;
        return Ok(Prepared {
            artifact: previous.clone(),
            args: vec!["-jar".into(), paper.file, "nogui".into()],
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
        args: vec!["-jar".into(), paper.file, "nogui".into()],
        notes,
    })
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
                true,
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
            net::download(client, &plan.installer_url, &path, expected, true, context).await?;
            path
        }
    };
    phase(context, "installing").await;
    let log = store.log_path(&format!(
        "forge-{}-{}.log",
        request.minecraft_version, nonce
    ))?;
    let args = vec![
        "-jar".to_owned(),
        installer_path.to_string_lossy().into_owned(),
        "--installServer".to_owned(),
        target.to_string_lossy().into_owned(),
    ];
    let outcome = installer::run(
        &runtime.program,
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
    };
    let mut notes = None;
    if let Some(previous) = previous
        && let Some(url) = previous.url.as_deref()
    {
        match net::download(client, url, destination, expected, false, context).await {
            Ok(downloaded) => {
                return Ok((
                    downloaded,
                    url.to_owned(),
                    previous.source.clone(),
                    Some("复用上次部署记录的下载地址".to_owned()),
                ));
            }
            Err(failure) if retryable(&failure) => {
                notes = Some(format!(
                    "上次记录的下载地址已失效（{}），重新解析来源",
                    failure.message
                ));
            }
            Err(failure) => return Err(failure),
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
                match net::download(client, &address.url, destination, expected, false, context)
                    .await
                {
                    Ok(downloaded) => return Ok((downloaded, address.url, "msl".into(), notes)),
                    Err(failure) if retryable(&failure) => {
                        notes = Some(format!(
                            "MSL 镜像下载失败（{}），已回退官方来源",
                            failure.message
                        ));
                    }
                    Err(failure) => return Err(failure),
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
    let downloaded =
        net::download(client, official_url, destination, expected, false, context).await?;
    Ok((
        downloaded,
        official_url.to_owned(),
        official_source.to_owned(),
        notes,
    ))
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
    match net::download(client, &address.url, &path, expected, true, context).await {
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
fn verify_artifact(target: &Path, artifact: &Artifact) -> bool {
    let path = target.join(&artifact.file);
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
    Ok(json!({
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
    }))
}

async fn phase(context: &TaskContext, name: &str) {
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
