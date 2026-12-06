//! 资源快照和订阅共用的 Worker 契约。

use serde::{Deserialize, Deserializer, Serialize, Serializer, de};

pub const RESOURCE_GET_ACTION: &str = "instance.resources.get";
pub const RESOURCE_WATCH_METHOD: &str = "/gsm.agent.v1.ResourceService/Watch";

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ResourceLimits {
    #[serde(
        default,
        deserialize_with = "optional_u32",
        skip_serializing_if = "Option::is_none"
    )]
    pub cpu_millicores: Option<u32>,
    #[serde(
        default,
        with = "optional_decimal",
        skip_serializing_if = "Option::is_none"
    )]
    pub memory_bytes: Option<u64>,
    #[serde(
        default,
        deserialize_with = "optional_u32",
        skip_serializing_if = "Option::is_none"
    )]
    pub task_limit: Option<u32>,
}

impl ResourceLimits {
    pub fn is_empty(&self) -> bool {
        self.cpu_millicores.is_none() && self.memory_bytes.is_none() && self.task_limit.is_none()
    }

    pub fn validate(&self) -> Result<(), &'static str> {
        if self.cpu_millicores == Some(0) {
            return Err("CPU 限额必须大于零，省略表示不设置");
        }
        if self.memory_bytes == Some(0) {
            return Err("内存限额必须大于零，省略表示不设置");
        }
        if self.task_limit == Some(0) {
            return Err("任务数限额必须大于零，省略表示不设置");
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ResourceQuery {
    pub instance_id: String,
    pub run_id: String,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ResourceSample {
    #[serde(with = "decimal")]
    pub sampled_at_unix_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cpu_percent: Option<f64>,
    #[serde(
        default,
        with = "optional_decimal",
        skip_serializing_if = "Option::is_none"
    )]
    pub memory_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memory_kind: Option<String>,
    #[serde(
        default,
        with = "optional_decimal",
        skip_serializing_if = "Option::is_none"
    )]
    pub task_count: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub task_kind: Option<String>,
    #[serde(
        default,
        with = "optional_decimal",
        skip_serializing_if = "Option::is_none"
    )]
    pub rx_bytes: Option<u64>,
    #[serde(
        default,
        with = "optional_decimal",
        skip_serializing_if = "Option::is_none"
    )]
    pub tx_bytes: Option<u64>,
    #[serde(
        default,
        with = "optional_decimal",
        skip_serializing_if = "Option::is_none"
    )]
    pub read_bytes: Option<u64>,
    #[serde(
        default,
        with = "optional_decimal",
        skip_serializing_if = "Option::is_none"
    )]
    pub write_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "ResourceLimits::is_empty")]
    pub limits: ResourceLimits,
}

impl ResourceSample {
    pub fn validate(&self) -> Result<(), &'static str> {
        if self.sampled_at_unix_ms == 0 {
            return Err("资源样本缺少采样时间");
        }
        if self
            .cpu_percent
            .is_some_and(|percent| !percent.is_finite() || percent < 0.0)
        {
            return Err("资源样本 CPU 使用率无效");
        }
        self.limits.validate()
    }
}

// 动态 Protobuf Struct 把数字解码成 double；这里只接受可精确表示的 u32 整数。
fn optional_u32<'de, D: Deserializer<'de>>(input: D) -> Result<Option<u32>, D::Error> {
    Option::<f64>::deserialize(input)?
        .map(|value| {
            if (0.0..=f64::from(u32::MAX)).contains(&value) && value.fract() == 0.0 {
                Ok(value as u32)
            } else {
                Err(de::Error::custom("资源限制须为可表示的非负整数"))
            }
        })
        .transpose()
}

fn parse_decimal<E: de::Error>(text: &str) -> Result<u64, E> {
    if text.is_empty() || text.len() > 20 || !text.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(E::custom("资源字节数或计数须为十进制无符号整数字符串"));
    }
    text.parse()
        .map_err(|_| E::custom("资源字节数或计数超出范围"))
}

mod decimal {
    use super::*;

    pub fn serialize<S: Serializer>(value: &u64, output: S) -> Result<S::Ok, S::Error> {
        output.collect_str(value)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(input: D) -> Result<u64, D::Error> {
        parse_decimal(&String::deserialize(input)?)
    }
}

mod optional_decimal {
    use super::*;

    pub fn serialize<S: Serializer>(value: &Option<u64>, output: S) -> Result<S::Ok, S::Error> {
        match value {
            Some(value) => output.collect_str(value),
            None => output.serialize_none(),
        }
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(input: D) -> Result<Option<u64>, D::Error> {
        Option::<String>::deserialize(input)?
            .map(|value| parse_decimal(&value))
            .transpose()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{from_value, json, to_value};

    #[test]
    fn exact_counters_and_missing_samples_survive_json() {
        let sample = ResourceSample {
            sampled_at_unix_ms: 1,
            rx_bytes: Some(u64::MAX),
            ..Default::default()
        };
        assert_eq!(sample.validate(), Ok(()));
        let value = to_value(&sample).unwrap();
        assert_eq!(
            value,
            json!({"sampledAtUnixMs":"1", "rxBytes":"18446744073709551615"})
        );
        assert_eq!(from_value::<ResourceSample>(value).unwrap(), sample);
    }

    #[test]
    fn a_protobuf_integer_is_accepted_but_not_fractional_overflow_or_zero_limits() {
        let good: ResourceLimits =
            from_value(json!({"cpuMillicores":500.0,"memoryBytes":"4294967296","taskLimit":10.0}))
                .unwrap();
        assert_eq!(good.validate(), Ok(()));
        assert_eq!(good.cpu_millicores, Some(500));
        assert_eq!(good.memory_bytes, Some(4_294_967_296));
        for invalid in [
            json!({"cpuMillicores":0.01}),
            json!({"cpuMillicores":4294967296.0}),
            json!({"memoryBytes":"18446744073709551616"}),
            json!({"memoryBytes":16}),
            json!({"memoryBytes":"+16"}),
        ] {
            assert!(from_value::<ResourceLimits>(invalid).is_err());
        }
        let zero: ResourceLimits = from_value(json!({"taskLimit":0})).unwrap();
        assert!(zero.validate().is_err());
        let omitted: ResourceLimits = from_value(json!({})).unwrap();
        assert!(omitted.is_empty());
        assert!(omitted.validate().is_ok());
    }
}
