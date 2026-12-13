use super::{Engine, EngineError, Result, query_value};
use crate::image;
use gsm_plugin_sdk::TaskContext;
use serde_json::{Value, json};

impl Engine {
    pub(crate) async fn environment(&self) -> Result<Value> {
        let info: Value = self.get(&self.path("/info")?).await?.decode()?;
        if info["ID"].as_str() != self.pinned_identity() || info["OSType"] != "linux" {
            return Err(EngineError::Protocol("Engine 身份或平台已改变".into()));
        }
        let arch = info["Architecture"].as_str().unwrap_or_default();
        let mirrors: Vec<_> = info["RegistryConfig"]["Mirrors"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .filter(|s| {
                !s.contains(['@', '?', '#'])
                    && (s.starts_with("https://") || s.starts_with("http://"))
            })
            .collect();
        Ok(
            json!({"ready":true,"status":"ready","engineId":self.pinned_identity(),"version":info["ServerVersion"],"architecture":arch,"registryMirrors":mirrors,"linuxAmd64":matches!(arch,"x86_64"|"amd64")}),
        )
    }
    async fn local_image(&self, reference: &str) -> Result<Option<Value>> {
        let path = self.path(&format!("/images/{}/json", query_value(reference)))?;
        let reply = match self.get(&path).await {
            Err(e) if e.is_not_found() => return Ok(None),
            other => other?,
        };
        let image = image::inspect(reference, &reply.decode()?)
            .map_err(|e| EngineError::Protocol(e.into()))?;
        Ok(Some(image))
    }
    pub(crate) async fn pull_image(
        &self,
        request: &image::Pull,
        ctx: &TaskContext,
    ) -> Result<Value> {
        let reference = &request.reference;
        let (repo, tag) = image::split(reference).ok_or_else(|| {
            EngineError::Invalid(
                "请提供带明确标签的仓库引用，不接受 URL、查询参数或缺失标签".into(),
            )
        })?;
        if self.environment().await?["linuxAmd64"] != true {
            return Err(EngineError::Protocol(
                "未确认 Engine 支持本机 linux/amd64".into(),
            ));
        }
        let prior = self.local_image(reference).await?;
        if !request
            .needs_pull(prior.is_some())
            .map_err(|e| EngineError::Protocol(e.into()))?
        {
            let local = prior.as_ref().expect("已有标签才会跳过拉取");
            return Ok(image::receipt(local.clone(), Some(local)));
        }
        if !request.update {
            self.check_identity().await?;
        }
        let path = self.path(&format!(
            "/images/create?fromImage={}&tag={}&platform=linux%2Famd64",
            query_value(repo),
            query_value(tag)
        ))?;
        self.pull_stream(&path, ctx, request).await?;
        self.check_identity().await.map_err(|_| {
            EngineError::Uncertain("拉取后无法核对原 Engine，请检查服务后刷新".into())
        })?;
        let result = self
            .local_image(reference)
            .await
            .map_err(|e| EngineError::Uncertain(format!("拉取后核对失败：{e}，请刷新后处理")))?
            .ok_or_else(|| {
                EngineError::Uncertain("拉取完成后未找到准确标签，请核对本机镜像".into())
            })?;
        if request.update && !matches!(self.environment().await, Ok(v) if v["linuxAmd64"] == true) {
            return Err(EngineError::Uncertain(
                "更新后无法核对原 Engine 和平台，请先查询原任务并刷新镜像".into(),
            ));
        }
        Ok(image::receipt(result, prior.as_ref()))
    }
}
