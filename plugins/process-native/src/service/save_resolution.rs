use super::{Answer, Fault, SaveRecord, Service, find, parse, store, writable};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

#[cfg(test)]
mod tests;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct ResolveSave {
    instance_id: Uuid,
    save_request_id: Uuid,
    revision: u64,
}

impl ResolveSave {
    pub fn parse(mut input: Value) -> Result<Self, Fault> {
        if !input["instanceId"].is_string() || !input["saveRequestId"].is_string() {
            return Err(Fault::invalid("实例 ID 和原保存请求号必须是 UUID 字符串"));
        }
        // Protobuf Struct 的数字经浮点传输，不能把舍入后的版本用作证据。
        let revision = input
            .get("revision")
            .and_then(Value::as_f64)
            .filter(|n| n.fract() == 0.0 && (1.0..=9_007_199_254_740_991.0).contains(n))
            .ok_or_else(|| Fault::invalid("核对保存需要可精确表示的正整数配置版本"))?;
        input["revision"] = Value::from(revision as u64);
        let request: Self = parse(input)?;
        if request.instance_id.is_nil() || request.save_request_id.is_nil() {
            return Err(Fault::invalid("核对保存需要非零实例 UUID 和原请求 UUID"));
        }
        Ok(request)
    }

    pub fn receipt(&self) -> Value {
        json!({"instanceId":self.instance_id,"saveRequestId":self.save_request_id,
               "revision":self.revision,"unchanged":true})
    }
}

impl Service {
    pub(super) fn resolve_save(&self, request: ResolveSave) -> Answer {
        let mut inner = self.inner.lock().unwrap();
        writable(&inner)?;
        let id = request.instance_id;
        let key = request.save_request_id;
        let revision = request.revision;
        let current = find(&inner.data, id)?;
        if current.instance_id != id || current.revision != revision {
            return Err(Fault::invalid(
                "实例身份或配置版本与原单不符，不能确认未保存",
            ));
        }
        // 替换文件后同步目录仍可能失败；内存未前进不保证盘上定义未前进。
        let disk = store::read_data(&self.path).map_err(|e| {
            Fault::internal(format!(
                "核对保存时读取持久状态失败：{e:#}；修复后按原号核对"
            ))
        })?;
        let persisted = find(&disk, id)?;
        if persisted.instance_id != id
            || persisted.revision != revision
            || disk.save_requests != inner.data.save_requests
        {
            return Err(Fault::unknown(
                "持久状态与当前 Runner 不符，不能确认未保存；请核查存储",
            ));
        }
        let seal = SaveRecord::Sealed {
            instance_id: id,
            revision,
        };
        match inner.data.save_requests.get(&key) {
            Some(previous) if *previous != seal => {
                return Err(Fault::invalid(
                    "原保存请求已执行或绑定其他实例、版本，不能确认未保存",
                ));
            }
            Some(_) => (),
            None => self
                .commit(&mut inner, |data| {
                    data.save_requests.insert(key, seal);
                })
                .map_err(|e| {
                    Fault::unknown(format!(
                        "封存原保存请求失败：{}；请核查存储后按原号核对",
                        e.message
                    ))
                })?,
        }
        Ok(request.receipt())
    }
}
