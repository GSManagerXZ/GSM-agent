use super::*;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{UnixListener, UnixStream},
    time::timeout,
};

const ID: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
const ALT_ID: &str = "abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789";

fn socket() -> (tempfile::TempDir, Engine, UnixListener) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("engine.sock");
    let listener = UnixListener::bind(&path).unwrap();
    (dir, Engine::new(path).unwrap(), listener)
}

fn pin(engine: &Engine) {
    engine
        .identity
        .set((ApiVersion(1, 44), "local-engine".into()))
        .unwrap();
}

async fn accept(listener: &UnixListener, expected: &str) -> (UnixStream, String, Vec<u8>) {
    let (mut socket, _) = timeout(Duration::from_secs(2), listener.accept())
        .await
        .unwrap()
        .unwrap();
    let (headers, body) = timeout(Duration::from_secs(2), async {
        let mut reader = BufReader::new(&mut socket);
        let mut line = String::new();
        reader.read_line(&mut line).await.unwrap();
        assert_eq!(line, format!("{expected} HTTP/1.1\r\n"));
        let mut headers = String::new();
        let mut length = 0;
        loop {
            line.clear();
            assert!(reader.read_line(&mut line).await.unwrap() > 0);
            if line == "\r\n" {
                break;
            }
            let lower = line.to_ascii_lowercase();
            if let Some(value) = lower.strip_prefix("content-length:") {
                length = value.trim().parse().unwrap();
            }
            headers.push_str(&lower);
        }
        let mut body = vec![0; length];
        reader.read_exact(&mut body).await.unwrap();
        (headers, body)
    })
    .await
    .unwrap();
    assert!(headers.contains("host: localhost\r\n"));
    (socket, headers, body)
}

async fn response(mut socket: UnixStream, status: &str, headers: &str, body: &str) {
    socket.write_all(format!("HTTP/1.1 {status}\r\nConnection: close\r\nContent-Length: {}\r\n{headers}\r\n{body}", body.len()).as_bytes()).await.unwrap();
}

async fn image_removal_mock(listener: &UnixListener, script: Vec<(String, Option<(&str, Value)>)>) {
    let (mut socket, _) = timeout(Duration::from_secs(2), listener.accept()).await.unwrap().unwrap();
    for (expected, response) in script {
        let mut reader = BufReader::new(&mut socket);
        let mut line = String::new();
        assert!(reader.read_line(&mut line).await.unwrap() > 0);
        assert_eq!(line, format!("{expected} HTTP/1.1\r\n"));
        loop {
            line.clear();
            assert!(reader.read_line(&mut line).await.unwrap() > 0);
            if line == "\r\n" { break; }
            assert!(!line.eq_ignore_ascii_case("connection: close\r\n"));
        }
        let Some((status, body)) = response else { return; };
        let body = body.to_string();
        socket.write_all(format!("HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}", body.len()).as_bytes()).await.unwrap();
    }
    // 证明命中失败条件后，没有派发下一条写入或重放 DELETE。
    let mut byte = [0];
    assert_eq!(timeout(Duration::from_secs(2), socket.read(&mut byte)).await.unwrap().unwrap(), 0);
}

/// 同一连接上依次核对 Engine、镜像，最后才创建；脚本结束后必须看到对端关闭。
async fn minecraft_create_mock(
    listener: &UnixListener,
    script: Vec<(String, Option<(&str, Value)>)>,
) {
    let (mut socket, _) = timeout(Duration::from_secs(2), listener.accept())
        .await
        .unwrap()
        .unwrap();
    for (expected, response) in script {
        let mut reader = BufReader::new(&mut socket);
        let mut line = String::new();
        assert!(reader.read_line(&mut line).await.unwrap() > 0);
        assert_eq!(line, format!("{expected} HTTP/1.1\r\n"));
        let mut length = 0;
        loop {
            line.clear();
            assert!(reader.read_line(&mut line).await.unwrap() > 0);
            if line == "\r\n" {
                break;
            }
            if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                length = value.trim().parse().unwrap();
            }
        }
        reader.read_exact(&mut vec![0; length]).await.unwrap();
        let Some((status, body)) = response else {
            return;
        };
        let body = body.to_string();
        socket.write_all(format!("HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}", body.len()).as_bytes()).await.unwrap();
    }
    let mut byte = [0];
    assert_eq!(
        timeout(Duration::from_secs(2), socket.read(&mut byte))
            .await
            .unwrap()
            .unwrap(),
        0
    );
}

#[tokio::test]
async fn minecraft_containers_are_created_only_from_the_image_verified_on_the_same_connection() {
    let image = format!("sha256:{ID}");
    let other = format!("sha256:{ALT_ID}");
    let reference = "docker.io/xiaozhu674/game_container:minecraft-java-latest";
    let info = (
        "GET /v1.44/info".into(),
        Some((
            "200 OK",
            json!({"ID":"local-engine","OSType":"linux","Architecture":"x86_64"}),
        )),
    );
    let create = "POST /v1.44/containers/create?name=gsm-minecraft-fixture".to_owned();
    let by_id = format!("GET /v1.44/images/sha256%3A{ID}/json");
    let by_tag =
        "GET /v1.44/images/docker.io%2Fxiaozhu674%2Fgame_container%3Aminecraft-java-latest/json"
            .to_owned();
    let created = json!({"Id":ID,"Warnings":null});
    let wire = json!({"Image":image,"Entrypoint":["/usr/bin/env"],"Cmd":["-i","/usr/bin/perl"]});
    // (选择方式, 请求路径, Engine 回执, HTTP 状态, 预期错误码；空字符串表示应当创建成功)
    for (selector, path, reply, status, expected) in [
        // 手工实例的镜像只有完整 ID、没有标签，amd64 才能执行助手程序。
        (
            MinecraftImage::Id(&image),
            by_id.clone(),
            json!({"Id":image,"Os":"linux","Architecture":"amd64"}),
            "200 OK",
            "",
        ),
        // 助手程序写死 amd64 系统调用号：arm64 即使身份正确也在创建前拒绝。
        (
            MinecraftImage::Id(&image),
            by_id.clone(),
            json!({"Id":image,"Os":"linux","Architecture":"arm64"}),
            "200 OK",
            "[MC_IMAGE_UNAVAILABLE]",
        ),
        (
            MinecraftImage::Id(&image),
            by_id.clone(),
            json!({"Id":other,"Os":"linux"}),
            "200 OK",
            "[MC_IMAGE_UNAVAILABLE]",
        ),
        (
            MinecraftImage::Id(&image),
            by_id.clone(),
            json!({"Id":image,"Os":"windows"}),
            "200 OK",
            "[MC_IMAGE_UNAVAILABLE]",
        ),
        (
            MinecraftImage::Id(&image),
            by_id.clone(),
            json!({"message":"No such image"}),
            "404 Not Found",
            "[MC_IMAGE_CHANGED]",
        ),
        // 带部署记录仍按项目镜像的准确标签核实。
        (
            MinecraftImage::Reference(reference),
            by_tag.clone(),
            json!({"Id":image,"Os":"linux","Architecture":"amd64","RepoTags":["xiaozhu674/game_container:minecraft-java-latest"]}),
            "200 OK",
            "",
        ),
        (
            MinecraftImage::Reference(reference),
            by_tag.clone(),
            json!({"Id":other,"Os":"linux","Architecture":"amd64","RepoTags":["xiaozhu674/game_container:minecraft-java-latest"]}),
            "200 OK",
            "[MC_IMAGE_CHANGED]",
        ),
        (
            MinecraftImage::Reference(reference),
            by_tag.clone(),
            json!({"message":"No such image"}),
            "404 Not Found",
            "[MC_IMAGE_CHANGED]",
        ),
    ] {
        let (_dir, engine, listener) = socket();
        pin(&engine);
        let mut script = vec![info.clone(), (path, Some((status, reply)))];
        if expected.is_empty() {
            script.push((create.clone(), Some(("201 Created", created.clone()))));
        }
        let (_, result) = timeout(Duration::from_secs(5), async {
            tokio::join!(
                minecraft_create_mock(&listener, script),
                engine.create_minecraft("gsm-minecraft-fixture", selector, &wire)
            )
        })
        .await
        .unwrap();
        if expected.is_empty() {
            assert_eq!(result.unwrap().id, ID);
        } else {
            assert!(
                matches!(result, Err(EngineError::Connect(ref reason)) if reason.contains(expected)),
                "{result:?}"
            );
        }
    }
    // 请求体不是完整镜像 ID 时根本不联系 Engine。
    let (_dir, engine, _listener) = socket();
    pin(&engine);
    let result = engine
        .create_minecraft(
            "gsm-minecraft-fixture",
            MinecraftImage::Id(&image),
            &json!({"Image":"latest"}),
        )
        .await;
    assert!(matches!(result, Err(EngineError::Invalid(_))));
}

#[tokio::test]
async fn image_remove_verifies_one_engine_and_exact_tag_without_destroying_sibling_tag() {
    let expected_id = format!("sha256:{ID}");
    let alternate_id = format!("sha256:{ALT_ID}");
    let request = crate::image::Remove { reference: "org/app:v1".into(), engine_id: "local-engine".into(), expected_image_id: expected_id.clone() };
    let url = "/v1.44/images/docker.io%2Forg%2Fapp%3Av1";
    let get_target = format!("GET {url}/json");
    let delete_target = format!("DELETE {url}?force=false&noprune=true");
    let get_id = format!("GET /v1.44/images/sha256%3A{ID}/json");
    let image = |id: &str, tags: &[&str]| json!({"Id":id,"Os":"linux","Architecture":"amd64","RepoTags":tags});
    let both = image(&expected_id, &["org/app:v1","org/app:spare"]);
    let others = image(&expected_id, &["org/app:spare"]);
    let missing = || Some(("404 Not Found",json!({"message":"No such image"})));
    let untagged = || Some(("200 OK",json!([{"Untagged":"org/app:v1"}])));
    for case in ["ok", "other_arch", "new_id", "wrong_engine", "missing", "stopped", "running", "configured", "tag_still_there", "wrong_tag_removed", "lost_reply", "late_conflict"] {
        let (_dir, engine, listener) = socket();
        pin(&engine);
        let engine_id = if case == "wrong_engine" { "replacement" } else { "local-engine" };
        let mut script = vec![("GET /v1.44/info".into(), Some(("200 OK",json!({"ID":engine_id,"OSType":"linux","Architecture":"x86_64"}))))];
        if case != "wrong_engine" {
            let containers = match case { "stopped" => json!([{"State":"exited","ImageID":expected_id}]), "running" => json!([{"State":"running","ImageID":expected_id}]), _ => json!([]) };
            script.push(("GET /v1.44/containers/json?all=1".into(),Some(("200 OK",containers))));
            let prior = match case { "missing" => missing(), "new_id" => Some(("200 OK",image(&alternate_id,&["org/app:v1"]))), "other_arch" => { let mut other_arch = both.clone(); other_arch["Architecture"] = json!("arm64"); Some(("200 OK",other_arch)) }, _ => Some(("200 OK",both.clone())) };
            script.push((get_target.clone(),prior));
        }
        match case {
            "ok" | "other_arch" => script.extend([(delete_target.clone(),untagged()),(get_target.clone(),missing()),(get_id.clone(),Some(("200 OK",others.clone())))]),
            "tag_still_there" => script.extend([(delete_target.clone(),untagged()),(get_target.clone(),Some(("200 OK",both.clone())))]),
            "wrong_tag_removed" => script.extend([(delete_target.clone(),Some(("200 OK",json!([{"Untagged":"org/app:spare"}])))),(get_target.clone(),missing())]),
            "lost_reply" => script.push((delete_target.clone(),None)),
            "late_conflict" => script.extend([(delete_target.clone(),Some(("409 Conflict",json!({"message":"secret injected by Engine"})))),(get_target.clone(),Some(("200 OK",both.clone())))]),
            _ => (),
        }
        let configured = if case == "configured" { "index.docker.io/org/app:v1" } else { "org/app:spare" };
        let (_, result) = timeout(Duration::from_secs(5), async {
            tokio::join!(image_removal_mock(&listener,script),engine.remove_image(&request, [configured].into_iter()))
        }).await.unwrap();
        match case {
            "ok" | "other_arch" => assert_eq!(result.unwrap(),json!({"engineId":"local-engine","reference":"org/app:v1","id":expected_id,"removed":true})),
            "new_id" => assert!(result.unwrap_err().to_string().contains("[IMAGE_CHANGED]")),
            "wrong_engine" => assert!(result.unwrap_err().to_string().contains("[IMAGE_ENGINE]")),
            "missing" => assert!(result.unwrap_err().to_string().contains("[IMAGE_MISSING]")),
            "stopped" | "running" | "configured" | "late_conflict" => {
                let error = result.unwrap_err().to_string();
                assert!(error.contains("[IMAGE_IN_USE]"));
                assert!(!error.contains("secret"));
            }
            _ => assert!(matches!(result, Err(EngineError::Uncertain(ref message)) if message.starts_with("[IMAGE_OUTCOME_UNKNOWN]"))),
        }
    }
}

async fn ping_and_version(listener: &UnixListener, ping_api: &str, min: &str, max: &str) {
    let (socket, _, _) = accept(listener, "GET /_ping").await;
    response(
        socket,
        "200 OK",
        &format!("API-Version: {ping_api}\r\n"),
        "OK",
    )
    .await;
    let (socket, _, _) = accept(listener, "GET /version").await;
    response(
        socket,
        "200 OK",
        "",
        &json!({"Version":"29.0.0","ApiVersion":max,"MinAPIVersion":min,"Os":"linux"}).to_string(),
    )
    .await;
}

#[tokio::test]
async fn inspect_and_verified_save_recheck_the_selected_tag_and_never_overwrite() {
    use crate::{image, model::Settings, reconcile::Service, steam_helper::minecraft};
    use uuid::Uuid;

    let (dir, engine, listener) = socket();
    let identity = crate::store::secure_open(&dir.path().join("node-identity.json"), true).unwrap();
    serde_json::to_writer(identity, &json!({"nodeId":Uuid::new_v4()})).unwrap();
    let settings = Settings {
        socket_path: engine.socket_path().into(),
    };
    let service = Service::new(dir.path(), &settings).unwrap();
    let game = dir.path().join("game");
    std::fs::create_dir(&game).unwrap();
    let image_id = format!("sha256:{ID}");
    let info = json!({"ID":"local-engine","OSType":"linux","Architecture":"x86_64","ServerVersion":"29.0.0"});
    assert!(service.inspect_image("no-tag").await.is_err());
    let other = "ghcr.io/team/game:v1";
    for reference in [minecraft::BEDROCK_IMAGE, steam::IMAGE, minecraft::IMAGE, other] {
        let short = reference
            .trim_start_matches("docker.io/")
            .trim_start_matches("library/");
        let probe = || async {
            ping_and_version(&listener, "1.44", "1.43", "1.44").await;
            let (socket, _, _) = accept(&listener, "GET /v1.44/info").await;
            response(socket, "200 OK", "", &info.to_string()).await;
        };
        let inspect = |id: Option<String>| {
            let reply = match id {
                Some(id) => (
                    "200 OK",
                    json!({"Id":id,"Os":"linux","Architecture":"amd64","RepoTags":[short]}),
                ),
                None => ("404 Not Found", json!({"message":"镜像不存在"})),
            };
            let path = format!("GET /v1.44/images/{}/json", query_value(reference));
            let script = vec![
                ("GET /v1.44/info".into(), Some(("200 OK", info.clone()))),
                (path, Some(reply)),
            ];
            image_removal_mock(&listener, script)
        };
        let serve = async |id| {
            probe().await;
            inspect(id).await;
        };
        let ((), missing) = tokio::join!(serve(None), service.inspect_image(reference));
        assert_eq!(missing.unwrap_err().message, image::MISSING);
        let ((), result) = tokio::join!(serve(Some(image_id.clone())), service.inspect_image(reference));
        assert_eq!(
            result.unwrap(),
            json!({"reference":reference,"engineId":"local-engine","id":image_id,"os":"linux","architecture":"amd64"})
        );
        let id = Uuid::new_v4();
        let input = json!({
            "createId":id,"name":"original","expectedEngineId":"local-engine","expectedImageId":image_id,
            "config":{"mode":"docker","image":reference,"workingDir":"/data","mounts":[{"source":game,"target":"/data"}]}
        });
        let request = || serde_json::from_value::<crate::model::Save>(input.clone()).unwrap();
        if reference == other {
            assert!(service.save_with_image(request()).await.is_err());
            continue;
        }
        let mut invalid = request();
        invalid.config.mounts[0].read_only = true;
        assert!(service.save_with_image(invalid).await.is_err());
        if reference != minecraft::IMAGE {
            let mut extra = request();
            let mut mount = extra.config.mounts[0].clone();
            mount.target = "/other".into();
            extra.config.mounts.push(mount);
            assert!(service.save_with_image(extra).await.is_err());
        }
        let mut stale = request();
        stale.expected_engine_id = Some("other-engine".into());
        let ((), result) = tokio::join!(probe(), service.save_with_image(stale));
        assert_eq!(result.unwrap_err().message, minecraft::CHANGED);
        let ((), result) = tokio::join!(
            serve(Some(format!("sha256:{ALT_ID}"))),
            service.save_with_image(request())
        );
        assert_eq!(result.unwrap_err().message, minecraft::CHANGED);
        let snapshot = service.store.snapshot().unwrap();
        assert!(!snapshot.instances.contains_key(&id));

        // 首个保存正等待 Engine 回执时，让同号保存和短标签移除与其竞争。
        let server = async {
            probe().await;
            let competing = service.save_with_image(request()).await.unwrap_err();
            assert_eq!(competing.message, minecraft::UNAVAILABLE);
            let remove = image::Remove {
                reference: short.into(),
                engine_id: "local-engine".into(),
                expected_image_id: image_id.clone(),
            };
            let busy = service.remove_image(remove).await.unwrap_err();
            assert!(busy.message.contains("[IMAGE_BUSY]"));
            inspect(Some(image_id.clone())).await;
        };
        let ((), result) = tokio::join!(server, service.save_with_image(request()));
        let saved = result.unwrap();
        assert_eq!(saved["config"]["image"], reference);
        assert_eq!(saved["state"], "stopped");
        let mut duplicate = request();
        duplicate.name = "changed".into();
        let existing = service.save_with_image(duplicate).await.unwrap_err();
        assert!(existing.message.contains("[MC_CREATE_ID_EXISTS]"));
        assert_eq!(service.query(Some(id)).await.unwrap(), saved);
    }
}

#[tokio::test]
async fn probes_supported_range_and_checks_engine_identity() {
    for (min, max, selected) in [("1.44", "1.52", "1.44"), ("1.24", "1.43", "1.43")] {
        let (_dir, engine, listener) = socket();
        let server = async {
            for id in ["engine-id", "other-engine"] {
                ping_and_version(&listener, max, min, max).await;
                let (socket, _, _) = accept(&listener, &format!("GET /v{selected}/info")).await;
                response(
                    socket,
                    "200 OK",
                    "",
                    &json!({"ID":id,"OSType":"linux","ServerVersion":"29.0.0"}).to_string(),
                )
                .await;
            }
        };
        let client = async {
            let info = engine.probe().await.unwrap();
            assert_eq!(
                info,
                EngineInfo {
                    id: "engine-id".into(),
                    api_version: selected.into(),
                    version: "29.0.0".into(),
                    resource_capabilities: ResourceCapabilities::default(),
                }
            );
            assert!(matches!(
                engine.clone().probe().await,
                Err(EngineError::Protocol(_))
            ));
        };
        tokio::join!(server, client);
    }
}

#[tokio::test]
async fn rejects_incompatible_versions_bad_ping_and_missing_id() {
    for (ping, min, max) in [("1.52", "1.45", "1.52"), ("1.51", "1.44", "1.52")] {
        let (_dir, engine, listener) = socket();
        let ((), probe) = tokio::join!(ping_and_version(&listener, ping, min, max), engine.probe());
        assert!(matches!(probe, Err(EngineError::Protocol(_))));
    }
    let (_dir, engine, listener) = socket();
    let serve = async {
        ping_and_version(&listener, "1.52", "1.44", "1.52").await;
        let (socket, _, _) = accept(&listener, "GET /v1.44/info").await;
        response(
            socket,
            "200 OK",
            "",
            r#"{"ID":"","OSType":"linux","ServerVersion":"29.0.0"}"#,
        )
        .await;
    };
    let ((), probe) = tokio::join!(serve, engine.probe());
    assert!(matches!(probe, Err(EngineError::Protocol(_))));
    assert!(matches!(
        engine.images().await,
        Err(EngineError::Connect(_))
    ));
}

#[tokio::test]
async fn lists_images_and_reads_necessary_container_metadata() {
    let (_dir, engine, listener) = socket();
    pin(&engine);
    let server = async {
        let (socket, _, _) = accept(&listener, "GET /v1.44/images/json").await;
        response(
            socket,
            "200 OK",
            "",
            &json!([
                {"Id":format!("sha256:{ID}"),"RepoTags":["busybox:latest"]},
                {"Id":format!("sha256:{ALT_ID}"),"RepoTags":null}
            ])
            .to_string(),
        )
        .await;
        let mut reply = json!({
            "Id":ID,"Image":format!("sha256:{ID}"),
            "State":{"Status":"exited","Running":false,"Paused":false,"Restarting":false,"OOMKilled":true,"Dead":false,
                "ExitCode":137,"Error":"", "StartedAt":"2026-12-06T01:02:03.123456789Z", "FinishedAt":"2026-12-06T01:02:04.123456789Z"},
            "Config":{"Labels":{"gsm.instance":"my-instance"},"Tty":true,"OpenStdin":true,"StdinOnce":false},
            "HostConfig":{"AutoRemove":false}
        });
        let (socket, _, _) = accept(&listener, &format!("GET /v1.44/containers/{ID}/json")).await;
        response(socket, "200 OK", "", &reply.to_string()).await;
        reply["Id"] = json!(ALT_ID);
        let (socket, _, _) = accept(&listener, &format!("GET /v1.44/containers/{ID}/json")).await;
        response(socket, "200 OK", "", &reply.to_string()).await;
    };
    let client = async {
        let images = engine.images().await.unwrap();
        assert_eq!(images[0].id, format!("sha256:{ID}"));
        assert_eq!(images[0].repo_tags, ["busybox:latest"]);
        assert!(images[1].repo_tags.is_empty());
        let inspect = engine.inspect(ID).await.unwrap();
        assert_eq!(inspect.id, ID);
        assert_eq!(inspect.labels["gsm.instance"], "my-instance");
        assert_eq!(inspect.image, format!("sha256:{ID}"));
        assert!(inspect.tty && inspect.open_stdin && !inspect.stdin_once && !inspect.auto_remove);
        assert!(
            !inspect.state.running
                && !inspect.state.restarting
                && !inspect.state.paused
                && !inspect.state.dead
        );
        assert_eq!(inspect.state.status, "exited");
        assert!(inspect.state.oom_killed && inspect.state.error.is_empty());
        assert_eq!(inspect.state.exit_code, 137);
        assert_eq!(inspect.state.started_at, "2026-12-06T01:02:03.123456789Z");
        assert_eq!(inspect.state.finished_at, "2026-12-06T01:02:04.123456789Z");
        assert!(matches!(
            engine.inspect(ID).await,
            Err(EngineError::Protocol(_))
        ));
    };
    tokio::join!(server, client);
}

#[tokio::test]
async fn full_ids_only_and_typed_requests_keep_parameters_literal() {
    let (_dir, engine, listener) = socket();
    pin(&engine);
    let server = async {
        let filter = "GET /v1.44/containers/json?all=true&filters=%7B%22label%22%3A%5B%22gsm.instance%3Da%26b%3D%2B%2F%25%22%5D%7D";
        let (socket, _, _) = accept(&listener, filter).await;
        response(
            socket,
            "200 OK",
            "",
            &json!([{"Id":ID,"Labels":{"gsm.instance":"a&b=+/%"}}]).to_string(),
        )
        .await;
        let (socket, _, _) = accept(&listener, filter).await;
        response(
            socket,
            "200 OK",
            "",
            &json!([{"Id":ID,"Labels":{"gsm.instance":"another"}}]).to_string(),
        )
        .await;
        let (socket, headers, body) = accept(
            &listener,
            "POST /v1.44/containers/create?name=game%26force%3Dtrue%20%25",
        )
        .await;
        assert!(headers.contains("content-type: application/json\r\n"));
        let value: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(
            value,
            json!({
                "Image":"image:local","Cmd":["hello world", "\"quoted\"", "a&b"],
                "Env":["EMPTY=", "PATH_LABEL=a=b"],"WorkingDir":"/app/game files",
                "Tty":true,"OpenStdin":true,"StdinOnce":false,"Labels":{"gsm.instance":"mine"},
                "ExposedPorts":{"3010/udp":{}},"HostConfig":{"AutoRemove":false,"NetworkMode":"bridge",
                    "PortBindings":{"3010/udp":[{"HostIp":"::1","HostPort":"3000"}]},
                    "Mounts":[{"Type":"bind","Source":"/opt/game files:/data","Target":"/app/game files","ReadOnly":true}]}
            })
        );
        response(
            socket,
            "201 Created",
            "",
            &json!({"Id":ID, "Warnings":[]}).to_string(),
        )
        .await;
        for (method, suffix, status) in [
            ("POST", "/start", "204 No Content"),
            ("POST", "/stop?t=19", "204 No Content"),
            ("POST", "/kill?signal=SIGKILL", "204 No Content"),
            ("DELETE", "?force=false&v=false", "204 No Content"),
            ("DELETE", "?force=false&v=true", "204 No Content"),
            ("POST", "/resize?h=31&w=92", "200 OK"),
        ] {
            let (socket, _, body) = accept(
                &listener,
                &format!("{method} /v1.44/containers/{ID}{suffix}"),
            )
            .await;
            assert!(body.is_empty());
            response(socket, status, "", "").await;
        }
    };
    let client = async {
        for bogus in [
            "abcdef",
            "named-container",
            "../../other",
            "foo%2Fstop",
            "game\r\nOther: header",
            &ID.to_ascii_uppercase(),
        ] {
            assert!(matches!(
                engine.start(bogus).await,
                Err(EngineError::Invalid(_))
            ));
            assert!(matches!(
                engine.inspect(bogus).await,
                Err(EngineError::Invalid(_))
            ));
        }
        assert!(matches!(
            engine.create("demo\r\n", &CreateConfig::default()).await,
            Err(EngineError::Invalid(_))
        ));
        assert!(matches!(
            engine.find_by_label("gsm.instance=x", "a").await,
            Err(EngineError::Invalid(_))
        ));
        assert!(matches!(
            engine.find_by_label("gsm.instance", "a\r\n").await,
            Err(EngineError::Invalid(_))
        ));
        assert_eq!(
            engine
                .find_by_label("gsm.instance", "a&b=+/%")
                .await
                .unwrap(),
            [ID]
        );
        assert!(matches!(
            engine.find_by_label("gsm.instance", "a&b=+/%").await,
            Err(EngineError::Protocol(_))
        ));
        assert_eq!(
            engine
                .create(
                    "game&force=true %",
                    &CreateConfig {
                        image: "image:local".into(),
                        cmd: vec!["hello world".into(), "\"quoted\"".into(), "a&b".into()],
                        env: vec!["EMPTY=".into(), "PATH_LABEL=a=b".into()],
                        working_dir: Some("/app/game files".into()),
                        labels: BTreeMap::from([("gsm.instance".into(), "mine".into())]),
                        host_config: CreateHostConfig {
                            port_bindings: BTreeMap::from([(
                                "3010/udp".into(),
                                vec![PortBinding {
                                    host_ip: "::1".into(),
                                    host_port: "3000".into()
                                }]
                            )]),
                            mounts: vec![BindMount {
                                source: "/opt/game files:/data".into(),
                                target: "/app/game files".into(),
                                read_only: true
                            }],
                            ..Default::default()
                        },
                    }
                )
                .await
                .unwrap()
                .id,
            ID
        );
        engine.start(ID).await.unwrap();
        engine.stop(ID, 19).await.unwrap();
        engine.kill(ID).await.unwrap();
        engine.delete(ID).await.unwrap();
        // 助手容器用 v=true 回收匿名卷；实例容器仍用 delete（v=false），绝不回收用户卷。
        engine.delete_helper(ID).await.unwrap();
        engine.resize(ID, 31, 92).await.unwrap();
    };
    tokio::join!(server, client);
}

#[tokio::test]
async fn distinguishes_connect_failures_authoritative_errors_and_lost_replies() {
    let (_dir, mut engine, listener) = socket();
    pin(&engine);
    let no_socket = Engine::new(engine.socket_path().with_extension("missing")).unwrap();
    assert!(matches!(
        no_socket.probe().await,
        Err(EngineError::Connect(_))
    ));
    assert!(matches!(
        Engine::new("tcp://localhost:2375"),
        Err(EngineError::Invalid(_))
    ));
    engine.request_timeout = Duration::from_millis(250);
    let serve = async {
        for (status, body) in [
            ("404 Not Found", "{\"message\":\"No such container\"}"),
            ("409 Conflict", "{\"message\":\"Container is running\"}"),
            ("500 Internal Server Error", "Docker could not reply"),
        ] {
            let (socket, _, _) = accept(
                &listener,
                &format!("DELETE /v1.44/containers/{ID}?force=false&v=false"),
            )
            .await;
            response(socket, status, "", body).await;
        }
        for (status, closes) in [
            ("500 Internal Server Error", true),
            ("404 Not Found", false),
        ] {
            let (mut socket, _, _) = accept(
                &listener,
                &format!("DELETE /v1.44/containers/{ID}?force=false&v=false"),
            )
            .await;
            socket
                .write_all(format!("HTTP/1.1 {status}\r\nContent-Length: 20\r\n\r\n{{").as_bytes())
                .await
                .unwrap();
            if !closes {
                let mut byte = [0];
                assert_eq!(
                    timeout(Duration::from_secs(2), socket.read(&mut byte))
                        .await
                        .unwrap()
                        .unwrap(),
                    0
                );
            }
        }
        let (socket, _, _) = accept(&listener, "POST /v1.44/containers/create?name=test").await;
        response(socket, "201 Created", "", r#"{"Id":"truncated"}"#).await;
        let (socket, _, _) = accept(&listener, &format!("POST /v1.44/containers/{ID}/start")).await;
        drop(socket);
        let (mut socket, _, _) =
            accept(&listener, &format!("POST /v1.44/containers/{ID}/start")).await;
        // 已交付但无响应直到客户端主动关闭。
        let mut byte = [0];
        assert_eq!(
            timeout(Duration::from_secs(2), socket.read(&mut byte))
                .await
                .unwrap()
                .unwrap(),
            0
        );
        let (mut socket, _, _) = accept(&listener, "GET /v1.44/images/json").await;
        socket
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 7\r\n\r\n[")
            .await
            .unwrap();
        // 头已收到也必须受同一预算约束，不能等响应体直到 EOF。
        assert_eq!(
            timeout(Duration::from_secs(2), socket.read(&mut byte))
                .await
                .unwrap()
                .unwrap(),
            0
        );
    };
    let client = async {
        let err = engine.delete(ID).await.unwrap_err();
        assert!(err.is_not_found() && !err.is_uncertain());
        assert!(
            matches!(err, EngineError::Http {status:404, message} if message == "No such container")
        );
        assert!(matches!(
            engine.delete(ID).await,
            Err(EngineError::Http { status: 409, .. })
        ));
        let err = engine.delete(ID).await.unwrap_err();
        assert!(!err.is_not_found() && !err.is_uncertain());
        assert!(
            matches!(err, EngineError::Http { status: 500, message } if message == "Docker could not reply")
        );
        for code in [500, 404] {
            let err = engine.delete(ID).await.unwrap_err();
            assert!(!err.is_not_found() && err.is_uncertain());
            assert!(
                matches!(err, EngineError::Uncertain(message) if message.contains(&code.to_string())),
                "missing status {code} in incomplete-response diagnostic"
            );
        }
        assert!(
            engine
                .create("test", &CreateConfig::default())
                .await
                .unwrap_err()
                .is_uncertain()
        );
        assert!(engine.start(ID).await.unwrap_err().is_uncertain());
        assert!(engine.start(ID).await.unwrap_err().is_uncertain());
        assert!(engine.images().await.unwrap_err().is_uncertain());
    };
    tokio::join!(serve, client);
}

#[tokio::test]
async fn tty_upgrade_keeps_preread_bytes_and_rejects_framed_streams() {
    let (_dir, engine, listener) = socket();
    pin(&engine);
    let serve = async {
        let (mut socket, headers, body) = accept(&listener, &format!("POST /v1.44/containers/{ID}/attach?stream=true&logs=false&stdin=true&stdout=true&stderr=true")).await;
        assert!(
            headers.contains("connection: upgrade\r\n")
                && headers.contains("upgrade: tcp\r\n")
                && body.is_empty()
        );
        socket.write_all(b"HTTP/1.1 101 UPGRADED\r\nConnection: Upgrade\r\nUpgrade: tcp\r\nContent-Type: application/vnd.docker.raw-stream\r\n\r\n\x1b[32mready").await.unwrap();
        let mut input = [0; 3];
        assert_eq!(
            timeout(Duration::from_secs(2), socket.read_exact(&mut input))
                .await
                .unwrap()
                .unwrap(),
            3
        );
        assert_eq!(&input, b"x\r\n");
        socket.write_all(b"\x00done").await.unwrap();
        let (mut socket, _, _) = accept(&listener, &format!("POST /v1.44/containers/{ID}/attach?stream=true&logs=false&stdin=false&stdout=true&stderr=true")).await;
        socket.write_all(b"HTTP/1.1 101 UPGRADED\r\nConnection: Upgrade\r\nUpgrade: tcp\r\nContent-Type: application/vnd.docker.multiplexed-stream\r\n\r\nbytes").await.unwrap();
    };
    let client = async {
        let mut stream = engine.attach(ID, true).await.unwrap();
        let mut output = [0; 10];
        timeout(Duration::from_secs(2), stream.read_exact(&mut output))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(&output, b"\x1b[32mready");
        stream.write_all(b"x\r\n").await.unwrap();
        let mut extra = [0; 5];
        timeout(Duration::from_secs(2), stream.read_exact(&mut extra))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(&extra, b"\x00done");
        drop(stream);
        assert!(matches!(
            engine.attach(ID, false).await,
            Err(EngineError::Protocol(_))
        ));
    };
    tokio::join!(serve, client);
}

#[tokio::test]
async fn rejects_oversized_bodies_without_false_success() {
    let (_dir, engine, listener) = socket();
    pin(&engine);
    assert!(matches!(
        engine
            .create(
                "test",
                &CreateConfig {
                    cmd: vec!["a".repeat(1024 * 1024)],
                    ..CreateConfig::default()
                }
            )
            .await,
        Err(EngineError::Invalid(_))
    ));
    let serve = async {
        let (mut socket, _, _) = accept(&listener, "POST /v1.44/containers/create?name=test").await;
        socket
            .write_all(
                b"HTTP/1.1 201 Created\r\nConnection: close\r\nContent-Length: 8388609\r\n\r\n",
            )
            .await
            .unwrap();
        let mut byte = [0];
        assert_eq!(
            timeout(Duration::from_secs(2), socket.read(&mut byte))
                .await
                .unwrap()
                .unwrap(),
            0
        );
    };
    let config = CreateConfig::default();
    let ((), result) = tokio::join!(serve, engine.create("test", &config));
    assert!(result.unwrap_err().is_uncertain());
}

#[tokio::test]
async fn single_stats_checks_full_id_and_cancellation_closes_socket() {
    let (_dir, engine, listener) = socket();
    pin(&engine);
    assert!(matches!(
        engine.stats("named-container").await,
        Err(EngineError::Invalid(_))
    ));
    let path = format!("GET /v1.44/containers/{ID}/stats?stream=false");
    let (received, ready) = tokio::sync::oneshot::channel();
    let server = async {
        let (socket, _, _) = accept(&listener, &path).await;
        response(socket, "200 OK", "", &json!({"id":ALT_ID}).to_string()).await;
        let (socket, _, _) = accept(&listener, &path).await;
        response(socket, "200 OK", "", &json!({"id":ID}).to_string()).await;
        let (mut socket, _, _) = accept(&listener, &path).await;
        socket
            .write_all(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n1\r\n{\r\n")
            .await
            .unwrap();
        received.send(()).unwrap();
        let mut byte = [0];
        let close = timeout(Duration::from_secs(2), socket.read(&mut byte))
            .await
            .unwrap();
        // 有未读的分块正文时，连接取消在部分 Linux 版本上回报 RST，而不是普通 EOF。
        assert!(
            matches!(close, Ok(0))
                || matches!(close, Err(error) if error.kind() == std::io::ErrorKind::ConnectionReset)
        );
    };
    let client = async {
        assert!(matches!(
            engine.stats(ID).await,
            Err(EngineError::Protocol(_))
        ));
        assert_eq!(engine.stats(ID).await.unwrap().id.as_deref(), Some(ID));
        tokio::select! {
            result = engine.stats(ID) => panic!("pending stats unexpectedly returned {result:?}"),
            result = ready => result.unwrap(),
        }
    };
    tokio::join!(server, client);
}

#[tokio::test]
async fn limited_create_uses_exact_host_fields_and_preserves_warning_presence() {
    let (_dir, engine, listener) = socket();
    pin(&engine);
    let serve = async {
        for reply in [
            json!({"Id":ID,"Warnings":["No memory support"]}),
            json!({"Id":ID,"Warnings":null}),
            json!({"Id":ID}),
        ] {
            let (socket, _, data) =
                accept(&listener, "POST /v1.44/containers/create?name=test").await;
            let request: Value = serde_json::from_slice(&data).unwrap();
            assert_eq!(
                request["HostConfig"],
                json!({"AutoRemove":false,"NetworkMode":"bridge","NanoCpus":125_000_000,"Memory":8_388_608,"PidsLimit":32,"PortBindings":{},"Mounts":[]})
            );
            assert_eq!(request["Tty"], true);
            assert_eq!(request["OpenStdin"], true);
            assert_eq!(request["StdinOnce"], false);
            response(socket, "201 Created", "", &reply.to_string()).await;
        }
    };
    let client = async {
        let mut config = CreateConfig::default();
        config.host_config.limits = HostLimits {
            nano_cpus: Some(125_000_000),
            memory: Some(8_388_608),
            pids_limit: Some(32),
        };
        assert_eq!(
            engine.create("test", &config).await.unwrap().warnings,
            Some(vec!["No memory support".into()])
        );
        assert_eq!(
            engine.create("test", &config).await.unwrap().warnings,
            Some(vec![])
        );
        assert_eq!(engine.create("test", &config).await.unwrap().warnings, None);
    };
    tokio::join!(serve, client);
}
