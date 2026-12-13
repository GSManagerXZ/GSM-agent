use crate::{model::error, net, state::Store};
use gsm_network_sdk::NetworkClient;
use gsm_plugin_sdk::{CallCode, CallError};
use serde_json::Value;
use std::time::Duration;

pub(crate) const BASE: &str = "https://api.mslmc.cn/v4";
pub(crate) const HOME: &str = "https://www.mslmc.cn";
pub(crate) const ATTRIBUTION: &str = "本服务由MSL开服器提供";
/// 下载地址接口有防滥用限制（1 小时 30 次、1 天 60 次），缓存必须比清单更久。
const ADDRESS_TTL: Duration = Duration::from_secs(6 * 3600);

pub(crate) struct Address {
    pub(crate) url: String,
    pub(crate) sha256: Option<String>,
}

pub(crate) struct Mirror<'a> {
    client: &'a NetworkClient,
    store: &'a Store,
    ttl: Duration,
}

impl<'a> Mirror<'a> {
    pub(crate) fn new(client: &'a NetworkClient, store: &'a Store, ttl: Duration) -> Self {
        Self { client, store, ttl }
    }

    /// `/mirrors/{server}`：镜像源支持的 MC 版本列表。
    pub(crate) async fn versions(&self, server: &str) -> Result<Vec<String>, CallError> {
        let body = self
            .call(
                &format!("mirrors/{server}"),
                &format!("msl.mirrors.{server}"),
                self.ttl,
            )
            .await?;
        let versions = body
            .get("versions")
            .and_then(Value::as_array)
            .ok_or_else(|| self.broken("versions 版本列表"))?;
        let mut output = Vec::new();
        for item in versions {
            if let Some(text) = item.as_str()
                && !text.is_empty()
                && text.len() <= 32
            {
                output.push(text.to_owned());
            }
        }
        if output.is_empty() {
            return Err(self.broken("非空的 versions 版本列表"));
        }
        Ok(output)
    }

    /// `/download/server/{server}/{version}`：下载直链与可选 SHA-256。
    pub(crate) async fn address(&self, server: &str, version: &str) -> Result<Address, CallError> {
        let body = self
            .call(
                &format!("download/server/{server}/{version}"),
                &format!("msl.address.{server}.{version}"),
                ADDRESS_TTL,
            )
            .await?;
        let url = body
            .get("url")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|url| url.starts_with("https://") || url.starts_with("http://"))
            .ok_or_else(|| self.broken("有效的 url 下载地址"))?;
        let sha256 = body
            .get("sha256")
            .and_then(Value::as_str)
            .map(|value| value.trim().to_ascii_lowercase())
            .filter(|value| {
                value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
            });
        Ok(Address {
            url: url.to_owned(),
            sha256,
        })
    }

    async fn call(&self, path: &str, key: &str, ttl: Duration) -> Result<Value, CallError> {
        if let Some(body) = self.store.cached_json_ttl(key, ttl) {
            return Ok(body);
        }
        let url = format!("{BASE}/{path}");
        let value = net::get_json(self.client, &url, "MSL 镜像请求").await?;
        let code = value.get("code").and_then(Value::as_i64).unwrap_or(-1);
        let message = value
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim();
        let rate_limited = code == 429
            || message.to_ascii_lowercase().contains("rate limit")
            || message.to_ascii_lowercase().contains("too many")
            || message.contains("限流")
            || message.contains("频率");
        if code != 200 {
            let detail = if message.is_empty() {
                String::new()
            } else {
                format!("（{message}）")
            };
            if rate_limited {
                return Err(error(
                    CallCode::ResourceExhausted,
                    format!(
                        "MSL 镜像返回 code={code}{detail}；MSL 镜像已触发限流，请稍后重试或联系管理员配置其他镜像源"
                    ),
                ));
            }
            return Err(error(
                CallCode::Unavailable,
                format!(
                    "MSL 镜像返回 code={code}{detail}；这不代表所请求的版本不存在，而是镜像暂不可用或触发了限流"
                ),
            ));
        }
        let data = value
            .get("data")
            .cloned()
            .filter(|data| !data.is_null())
            .ok_or_else(|| self.broken("data 内容"))?;
        if data.as_object().is_some_and(|object| object.is_empty())
            || data.as_array().is_some_and(|array| array.is_empty())
        {
            return Err(self.broken("data 内容"));
        }
        let _ = self.store.put_cache(key, &data);
        Ok(data)
    }

    fn broken(&self, field: &str) -> CallError {
        error(
            CallCode::Unavailable,
            format!("MSL 镜像响应缺少{field}；无法确认版本或下载地址，已按不可用处理"),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn attribution_and_endpoint_are_stable() {
        assert!(BASE.starts_with("https://"));
        assert!(ATTRIBUTION.contains("MSL"));
        assert!(HOME.starts_with("https://"));
        assert!(ADDRESS_TTL >= Duration::from_secs(3600));
    }
}
