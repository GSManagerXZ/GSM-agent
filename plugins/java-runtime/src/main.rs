mod archive;
mod catalog;
mod install;
mod star;
mod uninstall;

use anyhow::Context;
use gsm_network_sdk::NetworkClient;
use gsm_plugin_sdk::{
    Action, Call, CallCode, CallError, Hooks, Object, TaskContext, serve_with_tasks,
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{path::PathBuf, sync::Arc};
use uuid::Uuid;

struct Service {
    state: PathBuf,
    boot: String,
    broker: star::Broker,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct Query {
    task_id: Uuid,
}
fn decode<T: serde::de::DeserializeOwned>(input: Object) -> Result<T, CallError> {
    serde_json::from_value(Value::Object(input))
        .map_err(|_| CallError::invalid("JDK 参数缺失、类型不正确或包含未知字段，请刷新能力表"))
}
fn failure(e: anyhow::Error) -> CallError {
    CallError {
        code: CallCode::Unavailable,
        message: format!("{e:#}"),
    }
}
async fn handle(s: &Service, call: Call, ctx: TaskContext) -> Result<Object, CallError> {
    let result = match call.action.as_str() {
        "java.catalog" if gsm_java_home::image_managed() => {
            let target = if call.input.is_empty() {
                None
            } else {
                Some(decode(call.input)?)
            };
            catalog::image_catalog(target)
        }
        "java.catalog" if call.input.is_empty() => catalog::presets(),
        "java.catalog" => {
            let target: catalog::Target = decode(call.input)?;
            target
                .validate()
                .map_err(|e| CallError::invalid(e.to_string()))?;
            let a = catalog::resolve(&NetworkClient::new(&ctx), &target)
                .await
                .map_err(failure)?;
            json!({"target":target,"available":a.is_some(),"archive":a.and_then(|a|a.url.rsplit('/').next().map(str::to_owned))})
        }
        "java.list" if call.input.is_empty() => install::list(&s.state).map_err(failure)?,
        "java.list" => return Err(CallError::invalid("java.list 不接受参数")),
        "java.uninstallProbe" if call.input.is_empty() => {
            json!({"ready":!gsm_java_home::image_managed() && uninstall::ready(&ctx).await})
        }
        "java.uninstallProbe" => return Err(CallError::invalid("卸载守卫探测不接受参数")),
        "java.install" | "java.uninstall"
            if ctx.is_running_task() && gsm_java_home::image_managed() =>
        {
            return Err(failure(anyhow::anyhow!(
                "容器游戏不能访问节点私有 JDK，未更改环境；请选择镜像内置 JDK 或更换镜像"
            )));
        }
        "java.uninstall" if ctx.is_running_task() => {
            uninstall::run(&ctx, decode(call.input)?).await?
        }
        "java.install" if ctx.is_running_task() => {
            install::run(&s.state, &s.broker, &ctx, decode(call.input)?)
                .await
                .map_err(failure)?
        }
        "java.challenge" => s
            .broker
            .status(decode::<Query>(call.input)?.task_id, &s.boot),
        "java.respond" => {
            s.broker
                .respond(decode(call.input)?, &s.boot)
                .map_err(|e| CallError::invalid(e.to_string()))?;
            json!({"accepted":true})
        }
        _ => return Err(CallError::unknown_action()),
    };
    Ok(result.as_object().unwrap().clone())
}
fn actions() -> Vec<Action> {
    let id = json!({"type":"string","format":"uuid"});
    let obj = |props: Value, required: &[&str]| json!({"type":"object","properties":props,"required":required,"additionalProperties":false});
    let empty = obj(json!({}), &[]);
    let target = obj(
        json!({"provider":{"enum":["sponsor","adoptium","azul"]},"major":{"type":"integer","minimum":1,"maximum":65535},"channel":{"enum":["ga","ea"]}}),
        &["provider", "major", "channel"],
    );
    [
        ("java.catalog",json!({"oneOf":[empty,target]})),("java.list",empty),
        ("java.install",obj(json!({"target":target,"keyMode":{"enum":["public","plaintext","challenge"]}}),&["target"])),
        ("java.challenge",obj(json!({"taskId":id}),&["taskId"])),
        ("java.respond",obj(json!({"taskId":id,"challengeId":id,"bootId":id,"value":{"type":"string","writeOnly":true}}),&["taskId","challengeId","bootId","value"]))
    ].into_iter().map(|(name,schema)|Action{name:name.into(),input_schema:schema.as_object().unwrap().clone(),output_schema:json!({"type":"object"}).as_object().unwrap().clone()})
    .chain([
        ("java.uninstallProbe",obj(json!({}),&[]),obj(json!({"ready":{"type":"boolean"}}),&["ready"])),
        ("java.uninstall",obj(json!({"environmentId":id}),&["environmentId"]),obj(json!({"environmentId":id,"removed":{"const":true}}),&["environmentId","removed"])),
    ].into_iter().map(|(name,input,output)|Action{name:name.into(),input_schema:input.as_object().unwrap().clone(),output_schema:output.as_object().unwrap().clone()})).collect()
}
#[tokio::main]
async fn main() -> anyhow::Result<()> {
    if matches!(std::env::args().nth(1).as_deref(), Some("-V" | "--version")) {
        println!("{}", env!("CARGO_PKG_VERSION"));
        return Ok(());
    }
    let state =
        PathBuf::from(std::env::var_os("GSM_NODE_STATE_DIRECTORY").context("缺少节点状态目录")?)
            .canonicalize()?;
    std::fs::create_dir_all(gsm_java_home::root(&state))?;
    let s = Arc::new(Service {
        state,
        boot: std::env::var("GSM_AGENT_BOOT_ID")?,
        broker: star::Broker::default(),
    });
    serve_with_tasks(
        "java.runtime",
        env!("CARGO_PKG_VERSION"),
        actions(),
        vec!["java.install".into(), "java.uninstall".into()],
        move |call, ctx| {
            let s = s.clone();
            async move { handle(&s, call, ctx).await }
        },
        Hooks::default().with_bridge_imports(vec![gsm_network_sdk::import(), uninstall::import()]),
    )
    .await
}
