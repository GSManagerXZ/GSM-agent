use crate::{
    bedrock,
    catalog::Catalog,
    config::Config,
    deploy, docker, java, mirror,
    model::{BedrockRequest, CatalogQuery, DeploymentQuery, DeploymentRequest, error, invalid},
    net, paths,
    state::Store,
    worker::{DEPLOY, TASKS},
};
use gsm_network_sdk::{NetworkClient, RequestOptions};
use gsm_plugin_sdk::{Call, CallCode, CallError, Object, PluginConfig, TaskContext};
use serde::de::DeserializeOwned;
use serde_json::{Map, Value, json};
use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

pub(crate) struct Service {
    store: Arc<Store>,
    config: PluginConfig<Config>,
    tickets: crate::mods::Tickets,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Empty {}

impl Service {
    pub(crate) fn open(state: PathBuf, config: PluginConfig<Config>) -> anyhow::Result<Self> {
        Ok(Self {
            store: Arc::new(Store::open(&state)?),
            tickets: Default::default(),
            config,
        })
    }

    pub(crate) async fn handle(
        &self,
        call: Call,
        context: TaskContext,
    ) -> Result<Object, CallError> {
        if context.is_running_task() != TASKS.contains(&call.action.as_str()) {
            return Err(CallError::invalid("Minecraft 部署长操作只能通过任务执行"));
        }
        let input = call.input;
        match call.action.as_str() {
            "mods.prepare" | "mods.list" | "mods.install" | "mods.reconcile" => {
                let input = normalize_struct_numbers(Value::Object(input));
                object(
                    crate::mods::handle(
                        &self.store,
                        &self.tickets,
                        &call.action,
                        call.request_id,
                        input,
                        &context,
                    )
                    .await?,
                )
            }
            "environment.get" => {
                let _: Empty = decode(input)?;
                self.environment(&context).await
            }
            "bedrock.catalog" => {
                let _: Empty = decode(input)?;
                object(bedrock::catalog(&NetworkClient::new(&context)).await?)
            }
            "bedrock.submit" => {
                let request: BedrockRequest = decode(input)?;
                request.validate()?;
                let input = serde_json::to_value(&request)
                    .map_err(|_| error(CallCode::Internal, "Bedrock 部署参数无法编码"))?;
                let input = as_object(input)?;
                let snapshot = context
                    .tasks
                    .submit("bedrock.deploy", call.request_id, input)
                    .await
                    .map_err(|failure| error(CallCode::Unavailable, failure.message))?;
                object(json!({"task": snapshot}))
            }
            "bedrock.deploy" => {
                let request: BedrockRequest = decode(input)?;
                request.validate()?;
                object(bedrock::deploy(&self.store, request, &context).await?)
            }
            "catalog.get" => {
                let query: CatalogQuery = decode(input)?;
                query.validate()?;
                self.catalog(query, &context).await
            }
            "deployment.get" => {
                let query: DeploymentQuery = decode(input)?;
                self.deployment_get(query)
            }
            "deployment.submit" => {
                let request: DeploymentRequest = decode(input)?;
                request.validate()?;
                let value = serde_json::to_value(&request)
                    .map_err(|_| error(CallCode::Internal, "部署参数无法编码"))?;
                let input = as_object(value)?;
                let snapshot = context
                    .tasks
                    .submit(DEPLOY, call.request_id, input)
                    .await
                    .map_err(|failure| error(CallCode::Unavailable, failure.message))?;
                object(json!({"task": snapshot}))
            }
            DEPLOY => {
                let request: DeploymentRequest = decode(input)?;
                request.validate()?;
                let config = self.config.current();
                object(deploy::run(&self.store, &config, request, &context).await?)
            }
            _ => Err(CallError::unknown_action()),
        }
    }

    async fn environment(&self, context: &TaskContext) -> Result<Object, CallError> {
        let config = self.config.current();
        let client = NetworkClient::new(context);
        let system_java = java::find_system();
        let mut output = Map::new();
        output.insert("platform".into(), json!(std::env::consts::OS));
        output.insert("arch".into(), json!(std::env::consts::ARCH));
        output.insert(
            "supported".into(),
            json!(std::env::consts::ARCH == "x86_64"),
        );
        output.insert(
            "stateDirectory".into(),
            json!(self.store.data_root().display().to_string()),
        );
        output.insert(
            "config".into(),
            json!({
                "javaPath": config.java_path,
                "catalogCacheMinutes": config.catalog_cache_minutes,
                "installerTimeoutMinutes": config.installer_timeout_minutes,
            }),
        );
        let (configured, system, network, native, managed, image) = tokio::join!(
            describe_java(config.java_path.as_deref()),
            describe_java(system_java.as_deref()),
            tokio::time::timeout(std::time::Duration::from_secs(6), network_probe(&client)),
            tokio::time::timeout(std::time::Duration::from_secs(4), native_probe(context)),
            managed_status(context),
            docker::preflight(context),
        );
        output.insert("configuredJava".into(), configured);
        output.insert("systemJava".into(), system);
        output.insert(
            "runtimes".into(),
            self.store
                .runtime_report()
                .map_or_else(|_| json!([]), |items| json!(items)),
        );
        let timed_out = || json!({"ready":false,"reason":"只读环境探测超时，请稍后刷新"});
        output.insert(
            "networkEgress".into(),
            network.unwrap_or_else(|_| timed_out()),
        );
        output.insert(
            "processNative".into(),
            native.unwrap_or_else(|_| timed_out()),
        );
        output.insert("deploymentSchema".into(), json!(2));
        output.insert("managedJdk".into(), managed);
        output.insert("image".into(), image);
        output.insert("attribution".into(), json!(mirror::ATTRIBUTION));
        output.insert("home".into(), json!(mirror::HOME));
        Ok(output)
    }

    async fn catalog(
        &self,
        query: CatalogQuery,
        context: &TaskContext,
    ) -> Result<Object, CallError> {
        let config = self.config.current();
        let client = NetworkClient::new(context);
        let catalog = Catalog::new(&client, &self.store, &config);
        object(catalog.describe(&query).await?)
    }

    fn deployment_get(&self, query: DeploymentQuery) -> Result<Object, CallError> {
        let target = paths::normalize(&query.directory)?;
        match self.store.record(&target)? {
            Some(record) if record.core == crate::model::Core::Bedrock => object(json!({
                "directory": target,
                "deployment": bedrock::record_view(&record)?
            })),
            record => object(json!({"directory": target, "deployment": record})),
        }
    }
}

pub(crate) async fn managed_status(context: &TaskContext) -> Value {
    use gsm_plugin_sdk::BridgeMessage;
    let reply = tokio::time::timeout(std::time::Duration::from_secs(3), async {
        let mut stream = context.bridge.open("process.native", "gsm.jdk-guard", 1, "jdkProbe", Map::new()).await?;
        Ok::<_, gsm_plugin_sdk::BridgeError>(matches!(stream.recv().await?, Some(BridgeMessage::Event(event)) if event.get("ready") == Some(&Value::Bool(true))) && stream.recv().await?.is_none())
    }).await;
    if matches!(reply, Ok(Ok(true))) {
        json!({"ready":true})
    } else {
        json!({"ready":false,"reason":"未确认支持受管 JDK 的原生 Runner；请检查 process.native 是否已更新且已就绪"})
    }
}

async fn describe_java(path: Option<&Path>) -> Value {
    let Some(path) = path else {
        return Value::Null;
    };
    let shown = path.display().to_string();
    let probe = tokio::time::timeout(std::time::Duration::from_secs(2), java::probe(path))
        .await
        .unwrap_or_else(|_| Err(error(CallCode::Unavailable, "Java 版本只读探测超时")));
    match probe {
        Ok((major, version)) => json!({
            "path": shown,
            "present": true,
            "major": major,
            "version": version,
        }),
        Err(failure) => json!({
            "path": shown,
            "present": path.is_file(),
            "major": Value::Null,
            "error": failure.message,
        }),
    }
}

/// 用一次 HEAD 请求确认 `network.egress` 已就绪且节点能访问清单上游。
async fn network_probe(client: &NetworkClient) -> Value {
    let options = RequestOptions::new(
        "https://launchermeta.mojang.com/mc/game/version_manifest_v2.json",
        net::user_agent(),
    );
    match client.request(options, "HEAD", None).await {
        Ok(response) if response.head.is_success() => json!({
            "ready": true,
            "provider": "network.egress",
            "detail": "已通过 HEAD 请求确认出站联网可用",
        }),
        Ok(response) => json!({
            "ready": false,
            "provider": "network.egress",
            "reason": format!("版本清单返回 HTTP {}", response.head.status),
        }),
        Err(cause) => {
            let failure: CallError = cause.into();
            json!({
                "ready": false,
                "provider": "network.egress",
                "reason": failure.message,
            })
        }
    }
}

/// 只建立一次桥接流并立即关闭，用于确认 `process.native` 已安装、启用并就绪。
async fn native_probe(context: &TaskContext) -> Value {
    // 这是权宜之计：不能使用 `instance.save` 探测，因为它会创建实例，
    // 探测本身不应产生实例创建副作用。暂借 `steam.deployment.maintenance`
    // 作为通用健康检查契约的临时替代；未来请求 `process.native` 增加通用
    // `health.check` 契约。
    match context
        .bridge
        .open(
            "process.native",
            "steam.deployment.maintenance",
            1,
            "check",
            Map::new(),
        )
        .await
    {
        Ok(stream) => {
            drop(stream);
            json!({
                "ready": true,
                "provider": "process.native",
                "probe": "bridge-open",
                "detail": "桥接已建立；实例仍由调用方通过 instance.save 与 instance.start 创建",
            })
        }
        Err(failure) => {
            let reason = match failure.code.as_str() {
                "missing" => "process.native 未安装",
                "disabled" => "process.native 已禁用或正在卸载",
                "notReady" => "process.native 尚未就绪",
                "incompatible" => "process.native 版本低于依赖 >=0.3.5，或未导出维护检查契约",
                _ => "无法确认 process.native 可用",
            };
            json!({
                "ready": false,
                "provider": "process.native",
                "reason": reason,
                "detail": failure.message,
            })
        }
    }
}

fn decode<T: DeserializeOwned>(input: Object) -> Result<T, CallError> {
    serde_json::from_value(normalize_struct_numbers(Value::Object(input)))
        .map_err(|cause| invalid(format!("请求参数无效：{cause}")))
}

/// Protobuf Struct 把所有数值都编码为 double。将安全范围内的精确整数还原为 JSON 整数，
/// 以便 u16/u32 等强类型字段正常解码；小数、非有限数及超出 double 精确整数范围的值保持不变并由字段校验拒绝。
fn normalize_struct_numbers(value: Value) -> Value {
    match value {
        Value::Number(number) if number.is_f64() => {
            const MAX_EXACT_INTEGER: f64 = 9_007_199_254_740_991.0;
            match number.as_f64() {
                Some(value)
                    if value.is_finite()
                        && value.fract() == 0.0
                        && value.abs() <= MAX_EXACT_INTEGER =>
                {
                    if value >= 0.0 {
                        Value::Number(serde_json::Number::from(value as u64))
                    } else {
                        Value::Number(serde_json::Number::from(value as i64))
                    }
                }
                _ => Value::Number(number),
            }
        }
        Value::Array(values) => {
            Value::Array(values.into_iter().map(normalize_struct_numbers).collect())
        }
        Value::Object(values) => Value::Object(
            values
                .into_iter()
                .map(|(key, value)| (key, normalize_struct_numbers(value)))
                .collect(),
        ),
        value => value,
    }
}

fn as_object(value: Value) -> Result<Object, CallError> {
    match value {
        Value::Object(map) => Ok(map),
        _ => Err(error(CallCode::Internal, "响应不是 JSON 对象")),
    }
}

fn object(value: Value) -> Result<Object, CallError> {
    as_object(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn protobuf_struct_integral_numbers_decode_for_deployment_fields() {
        let input = json!({
            "core":"vanilla",
            "minecraftVersion":"1.21.4",
            "directory": if cfg!(windows) { r"D:\servers\mc" } else { "/srv/mc" },
            "acceptEula":true,
            "memory":{"minMb":1024.0,"maxMb":2048.0},
            "server":{"port":25576.0,"onlineMode":false,"maxPlayers":4.0,"motd":"test","levelName":"world"}
        });
        let object = input.as_object().unwrap().clone();
        let request: DeploymentRequest =
            decode(object).unwrap_or_else(|failure| panic!("{}", failure.message));
        assert_eq!(request.memory.min_mb, 1024);
        assert_eq!(request.memory.max_mb, 2048);
        assert_eq!(request.server.unwrap().port, 25576);
    }

    #[test]
    fn protobuf_struct_fractional_values_are_not_rounded_to_integers() {
        let value = normalize_struct_numbers(json!({"nested":[1.5,2.0]}));
        assert_eq!(value, json!({"nested":[1.5,2]}));
    }
}
