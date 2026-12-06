use super::Runtime;
use crate::worker::bridge::{self, Endpoint};
use gsm_plugin_sdk::{BridgeError, Object};

impl Runtime {
    pub(crate) fn bridge_hub(&self) -> bridge::Hub {
        self.bridge.clone()
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn open_bridge(
        &self,
        plugin: &str,
        generation: u64,
        endpoint: &Endpoint,
        stream_id: u64,
        provider: &str,
        contract: &str,
        version: u32,
        operation: String,
        params: Object,
    ) -> Result<(), BridgeError> {
        if plugin == provider {
            return Err(BridgeError::new("invalidArgument", "桥接流不能自路由"));
        }
        let shown = self.visible.read().unwrap();
        let caller = shown
            .current
            .get(plugin)
            .filter(|entry| entry.number == generation && shown.is_ready(plugin))
            .ok_or_else(bridge::unavailable)?;
        if shown.shutting_down {
            return Err(bridge::unavailable());
        }
        if !caller
            .worker
            .bridge_imports
            .iter()
            .any(|cap| cap.matches(provider, contract, version, &operation))
        {
            return Err(BridgeError::new(
                "invalidArgument",
                "调用 Worker 未声明此桥接能力",
            ));
        }
        let installed = shown
            .snapshot
            .plugins
            .get(provider)
            .ok_or_else(|| BridgeError::new("missing", "桥接提供方未安装"))?;
        if !installed.enabled || installed.uninstall_pending {
            return Err(BridgeError::new("disabled", "桥接提供方已禁用或正在卸载"));
        }
        let target = shown
            .current
            .get(provider)
            .filter(|_| shown.is_ready(provider))
            .ok_or_else(|| BridgeError::new("notReady", "桥接提供方尚未就绪"))?;
        if !target
            .worker
            .bridge_exports
            .iter()
            .any(|cap| cap.matches(provider, contract, version, &operation))
        {
            return Err(BridgeError::new(
                "incompatible",
                "桥接提供方未导出匹配的契约版本或操作",
            ));
        }
        self.bridge.open(
            endpoint,
            &target.worker.bridge_endpoint,
            stream_id,
            operation,
            params,
        )
    }
}
